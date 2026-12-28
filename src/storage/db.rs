//! SQLite layer of the library: schema, migrations, corruption recovery and every query.
//!
//! The database is the source of truth; `crate::library` keeps an in-memory copy of the
//! track table and talks to this type through a mutex. All user-provided values are bound
//! as parameters. SQL text is only ever assembled from the constant column lists below.
use crate::model::{
    CheckVerdict, Correction, Credits, FileCheck, FileText, Play, ReplayGainTags, Track, TrackId,
};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, params};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// File name of the library database inside the data directory.
pub const DB_FILE_NAME: &str = "library.db";

/// Number of history rows kept; older plays are trimmed when new ones are recorded.
const HISTORY_KEEP_ROWS: i64 = 20_000;

/// The longest a play can have been listened to: a week of sound in one playthrough
/// of one song, which no listener's play comes near. A longer time is a damaged
/// record's (library data that was taken in), and is read as not known: the
/// statistics add these times up, and a few such numbers go over the edge of theirs.
pub const MAX_LISTENED_MS: u64 = 7 * 24 * 3_600_000;

/// Ordered migration list. Entry `i` upgrades the schema from version `i` to `i + 1`;
/// the current version is stored in `PRAGMA user_version`.
const MIGRATIONS: &[&str] = &[
    SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7, SCHEMA_V8,
    SCHEMA_V9, SCHEMA_V10, SCHEMA_V11,
];

/// v11:
/// - `tracks.credits`: what the file's tags name beyond what every song has (see
///   `model::Credits`), as JSON; NULL: nothing. Filled as the files are read again
///   (`library::scan::TEXT_RULES`).
/// - The other details of a song the listener can correct, kept as `SCHEMA_V10` keeps
///   the first three: a `_set` column says that a number is corrected.
const SCHEMA_V11: &str = "
ALTER TABLE tracks ADD COLUMN credits TEXT;
ALTER TABLE tracks ADD COLUMN fix_title TEXT;
ALTER TABLE tracks ADD COLUMN fix_artist TEXT;
ALTER TABLE tracks ADD COLUMN fix_genre TEXT;
ALTER TABLE tracks ADD COLUMN fix_year INTEGER;
ALTER TABLE tracks ADD COLUMN fix_year_set INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tracks ADD COLUMN fix_track INTEGER;
ALTER TABLE tracks ADD COLUMN fix_track_set INTEGER NOT NULL DEFAULT 0;
";

/// What the listener corrected of a song's album details in the library (see
/// `model::Correction`): the album, the album artist and the disc number, each NULL
/// where the file's tag stands. `fix_disc_set` says whether the disc number is
/// corrected (`fix_disc` NULL then means "no disc number"). The columns that the
/// scan writes keep what the file says; these are laid over them where the songs
/// are read into memory.
const SCHEMA_V10: &str = "
ALTER TABLE tracks ADD COLUMN fix_album TEXT;
ALTER TABLE tracks ADD COLUMN fix_album_artist TEXT;
ALTER TABLE tracks ADD COLUMN fix_disc INTEGER;
ALTER TABLE tracks ADD COLUMN fix_disc_set INTEGER NOT NULL DEFAULT 0;
";

const SCHEMA_V1: &str = "
CREATE TABLE roots (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    path          BLOB NOT NULL UNIQUE,
    last_scan_at  INTEGER
);
CREATE TABLE tracks (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    path           BLOB NOT NULL UNIQUE,
    root_id        INTEGER REFERENCES roots(id) ON DELETE CASCADE,
    available      INTEGER NOT NULL DEFAULT 1,
    title          TEXT NOT NULL,
    artist         TEXT NOT NULL,
    album_artist   TEXT NOT NULL,
    album          TEXT NOT NULL,
    album_key      INTEGER NOT NULL,
    compilation    INTEGER NOT NULL DEFAULT 0,
    disc_no        INTEGER,
    track_no       INTEGER,
    year           INTEGER,
    genre          TEXT NOT NULL,
    duration_ms    INTEGER NOT NULL,
    codec          TEXT NOT NULL,
    container      TEXT NOT NULL,
    sample_rate    INTEGER NOT NULL,
    channels       INTEGER NOT NULL,
    bit_depth      INTEGER,
    bitrate_kbps   INTEGER,
    file_size      INTEGER NOT NULL,
    mtime_ns       INTEGER NOT NULL,
    rg_track_gain  REAL,
    rg_track_peak  REAL,
    rg_album_gain  REAL,
    rg_album_peak  REAL,
    art_id         TEXT,
    favorite       INTEGER NOT NULL DEFAULT 0,
    play_count     INTEGER NOT NULL DEFAULT 0,
    last_played_at INTEGER,
    added_at       INTEGER NOT NULL
);
CREATE INDEX tracks_root ON tracks(root_id);
CREATE TABLE playlists (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE playlist_items (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    track_id    INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL
);
CREATE INDEX playlist_items_order ON playlist_items(playlist_id, position);
CREATE INDEX playlist_items_track ON playlist_items(track_id);
CREATE TABLE history (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    track_id  INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    played_at INTEGER NOT NULL
);
CREATE INDEX history_track ON history(track_id);
CREATE TABLE queue (
    position INTEGER PRIMARY KEY,
    item_id  INTEGER NOT NULL,
    track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE
);
CREATE INDEX queue_track ON queue(track_id);
CREATE TABLE kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;
";

/// v2:
/// - `tracks.art_from_folder` remembers whether a track's artwork came from an image
///   file in its folder (rather than from the audio file itself), so that adding,
///   replacing or removing that image can update the track without re-reading the
///   audio file.
/// - `roots.unconfirmed_after` is set while a folder's path exists but none of its known
///   files were found there (a stale mount point, a recreated directory). It holds the
///   highest track id from before that was noticed: only tracks up to that id can later
///   prove that the path leads to the known folder again.
const SCHEMA_V2: &str = "
ALTER TABLE tracks ADD COLUMN art_from_folder INTEGER NOT NULL DEFAULT 0;
ALTER TABLE roots ADD COLUMN unconfirmed_after INTEGER;
";

/// Version 3: leveling values the app measured itself for files without ReplayGain tags.
/// A row belongs to one state of the file (`of_mtime_ns`, `of_file_size`): when the file
/// changes, the row no longer matches and is not read. The column names differ from
/// those of `tracks` so that the two can be joined without qualifying anything.
const SCHEMA_V3: &str = "
CREATE TABLE loudness (
    track_id      INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    of_mtime_ns   INTEGER NOT NULL,
    of_file_size  INTEGER NOT NULL,
    m_track_gain  REAL NOT NULL,
    m_track_peak  REAL NOT NULL,
    m_album_gain  REAL,
    m_album_peak  REAL
);
";

/// What another player knew about a song: `(track, plays, last played, added, loved)`
/// (times in Unix seconds).
pub type ListeningRow = (TrackId, u32, Option<i64>, Option<i64>, bool, u8);

/// A place left off in a song that another record brings: the song, the place in
/// milliseconds, and when it was saved (Unix seconds).
pub type PlaceRow = (TrackId, u64, i64);

/// What another record brings (see [`Db::take_over`]), beside its playlists.
#[derive(Debug, Clone, Copy, Default)]
pub struct Brought<'a> {
    pub rows: &'a [ListeningRow],
    pub plays: &'a [Play],
    /// What is corrected of a song after it (not only what the record adds).
    pub corrections: &'a [(TrackId, Correction)],
    pub places: &'a [PlaceRow],
}

/// What [`Db::take_over`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenOver {
    /// How many playlists were made.
    pub playlists: usize,
    /// How many plays were added.
    pub plays: usize,
    /// For each of the corrections the compilation flag of the song's file; `None`:
    /// the song is not there (see [`Db::set_corrections`]).
    pub compilations: Vec<Option<bool>>,
    /// The places that were taken; not those the library knows better.
    pub places: Vec<PlaceRow>,
}

const KV_UPSERT_SQL: &str = "INSERT INTO kv (key, value) VALUES (?1, ?2) \
                             ON CONFLICT(key) DO UPDATE SET value = excluded.value";

/// Version 4:
/// - `resume_points`: where the user left off in a long track (see the player's
///   "resume long tracks").
/// - `checks`: the results of the file check (integrity, dynamic range, true peak),
///   like `loudness` tied to one state of the file.
const SCHEMA_V4: &str = "
CREATE TABLE resume_points (
    track_id     INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    position_ms  INTEGER NOT NULL,
    saved_at     INTEGER NOT NULL
);
CREATE TABLE checks (
    track_id     INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    of_mtime_ns  INTEGER NOT NULL,
    of_file_size INTEGER NOT NULL,
    c_verdict    INTEGER NOT NULL,
    c_dr         REAL,
    c_true_peak  REAL,
    checked_at   INTEGER NOT NULL
);
";

/// Files whose songs the user removed from the library while the files stayed where
/// they are: a scan of their folder passes them by, so that what was removed stays
/// removed (see `Library::remove_tracks`). A track of a CUE sheet is here under the
/// path the library gives it.
const SCHEMA_V6: &str = "
CREATE TABLE removed_files (
    path BLOB PRIMARY KEY
) WITHOUT ROWID;
";

/// The listener's rating of a song: 1 to 5 stars, 0 for none.
const SCHEMA_V7: &str = "
ALTER TABLE tracks ADD COLUMN rating INTEGER NOT NULL DEFAULT 0;
";

/// How long a counted play was listened to, in milliseconds (see `model::Play`). The
/// plays that were counted before there was this column have none.
const SCHEMA_V8: &str = "
ALTER TABLE history ADD COLUMN listened_ms INTEGER;
";

/// A print of each file's sound (see `audio::decoder::sound_print`), made of one
/// state of the file like a check: by it a file of the same size and tags as one
/// that went is told to hold other audio, and one under other tags and names is
/// offered for a missing song, to be heard (a print is of the start of the audio
/// only, so it links nothing by itself). No print (NULL) for a file none could be
/// made of.
const SCHEMA_V9: &str = "
CREATE TABLE prints (
    track_id     INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    of_mtime_ns  INTEGER NOT NULL,
    of_file_size INTEGER NOT NULL,
    print        BLOB
) WITHOUT ROWID;
";

/// Tracks of media servers on the network (see `library::remote`). They are not part of
/// the library: they are kept so that the play queue can name them and be restored.
/// Their queue entries have a table of their own, so that every entry still refers to
/// a row that exists (`queue.track_id` refers to `tracks`).
const SCHEMA_V5: &str = "
CREATE TABLE remote_tracks (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    url          TEXT NOT NULL UNIQUE,
    server       TEXT NOT NULL,
    title        TEXT NOT NULL,
    artist       TEXT NOT NULL,
    album_artist TEXT NOT NULL,
    album        TEXT NOT NULL,
    track_no     INTEGER,
    genre        TEXT NOT NULL,
    duration_ms  INTEGER NOT NULL,
    container    TEXT NOT NULL,
    sample_rate  INTEGER NOT NULL,
    channels     INTEGER NOT NULL,
    bit_depth    INTEGER,
    file_size    INTEGER NOT NULL,
    art_url      TEXT,
    art_id       TEXT,
    added_at     INTEGER NOT NULL
);
CREATE TABLE remote_queue (
    position  INTEGER PRIMARY KEY,
    item_id   INTEGER NOT NULL,
    remote_id INTEGER NOT NULL REFERENCES remote_tracks(id) ON DELETE CASCADE
);
CREATE INDEX remote_queue_track ON remote_queue(remote_id);
";

/// The place left off in track `from` becomes that of track `to`, unless `to` has one
/// that was saved later: for a row that is about to go into another. The place is the
/// listener's, like the plays, and would go with the row otherwise.
fn hand_resume_point(conn: &Connection, to: TrackId, from: TrackId) -> SqlResult<()> {
    conn.execute(
        "INSERT INTO resume_points (track_id, position_ms, saved_at) \
         SELECT ?1, position_ms, saved_at FROM resume_points WHERE track_id = ?2 \
         ON CONFLICT(track_id) DO UPDATE SET position_ms = excluded.position_ms, \
           saved_at = excluded.saved_at \
         WHERE excluded.saved_at > resume_points.saved_at",
        params![to, from],
    )?;
    Ok(())
}

/// What the listener corrected of the row `from` of `table` (`tracks`, or the rows that
/// were kept aside, see [`KEPT_ASIDE`]) becomes that of track `to`, where nothing of
/// that one is corrected itself.
fn hand_correction(conn: &Connection, to: TrackId, table: &str, from: TrackId) -> SqlResult<()> {
    conn.execute(
        &format!(
            "UPDATE tracks SET ({cols}) = (SELECT {cols} FROM {table} WHERE id = ?2) \
             WHERE id = ?1 AND {nothing}",
            cols = *FIX_COLS,
            nothing = *NOTHING_FIXED
        ),
        params![to, from],
    )?;
    Ok(())
}

/// The tables in which [`Db::absorb_track_undoable`] keeps the row that goes and what
/// was found out about its file: the name there, the table it is a copy of, and the
/// column that names the track.
const KEPT_ASIDE: [(&str, &str, &str); 3] = [
    ("gone_tracks", "tracks", "id"),
    ("gone_loudness", "loudness", "track_id"),
    ("gone_checks", "checks", "track_id"),
];

/// The place left off in a track as it is stored: the position and when it was saved.
fn resume_row(conn: &Connection, track: TrackId) -> SqlResult<Option<(i64, i64)>> {
    conn.query_row(
        "SELECT position_ms, saved_at FROM resume_points WHERE track_id = ?1",
        params![track],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// What the listener did with a track, as [`Db::absorb_track`] merges it. (Not how often
/// it was played: the plays of a row that goes are added, and taken off again.)
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptState {
    favorite: bool,
    last_played_at: Option<i64>,
    rating: u8,
    added_at: i64,
    /// What the listener corrected of its album details (see `model::Correction`).
    correction: Correction,
    /// The place left off in it: the position, and when it was saved.
    resume: Option<(i64, i64)>,
}

impl KeptState {
    fn of(conn: &Connection, row: &StoredTrack) -> SqlResult<Self> {
        Ok(Self {
            favorite: row.track.favorite,
            last_played_at: row.track.last_played_at,
            rating: row.track.rating,
            added_at: row.track.added_at,
            correction: row.correction.clone().unwrap_or_default(),
            resume: resume_row(conn, row.track.id)?,
        })
    }

    /// The same once a row with `other` has been taken in. (What was corrected and the
    /// file says itself is not left out: see `SETTLE_CORRECTIONS_SQL`.)
    fn with(&self, other: &Self, corrections: bool) -> Self {
        let resume = match (self.resume, other.resume) {
            (Some(own), Some(came)) => Some(if came.1 > own.1 { came } else { own }),
            (own, came) => own.or(came),
        };
        Self {
            favorite: self.favorite || other.favorite,
            last_played_at: self.last_played_at.max(other.last_played_at),
            rating: if self.rating == 0 {
                other.rating
            } else {
                self.rating
            },
            added_at: self.added_at.min(other.added_at),
            correction: if corrections && self.correction.is_empty() {
                other.correction.clone()
            } else {
                self.correction.clone()
            },
            resume,
        }
    }

    /// This state of a row that had `was` before and would have had `now` instead: what
    /// is as it was then is as in `now`, and what was changed since stays.
    fn had_it_been(&self, was: &Self, now: &Self) -> Self {
        fn either<T: Clone + PartialEq>(is: &T, was: &T, now: &T) -> T {
            if is == was { now } else { is }.clone()
        }
        Self {
            favorite: either(&self.favorite, &was.favorite, &now.favorite),
            last_played_at: either(
                &self.last_played_at,
                &was.last_played_at,
                &now.last_played_at,
            ),
            rating: either(&self.rating, &was.rating, &now.rating),
            added_at: either(&self.added_at, &was.added_at, &now.added_at),
            correction: either(&self.correction, &was.correction, &now.correction),
            resume: either(&self.resume, &was.resume, &now.resume),
        }
    }
}

/// A row that went into another one: what each had, and what the row that stays had
/// then.
#[derive(Debug, Clone)]
struct Merge {
    keep: TrackId,
    gone: TrackId,
    before: KeptState,
    brought: KeptState,
    /// What was corrected of the row that went went along.
    corrections: bool,
    merged: KeptState,
}

/// Takes the merge of row `gone` into row `keep` out of `merges` (in the order in which
/// they were made): those into the same row after it are then as if it had never been
/// made. Returns what the row had after the last of them, and what it would have had
/// without that one; `None` where there is no such merge.
fn unmerge(
    merges: &mut Vec<Merge>,
    keep: TrackId,
    gone: TrackId,
) -> Option<(KeptState, KeptState)> {
    let at = merges
        .iter()
        .position(|merge| merge.keep == keep && merge.gone == gone)?;
    let undone = merges.remove(at);
    let (mut was, mut now) = (undone.merged, undone.before);
    for later in merges[at..].iter_mut().filter(|later| later.keep == keep) {
        let before = later.before.had_it_been(&was, &now);
        let mut merged = before.with(&later.brought, later.corrections);
        if before.correction == later.before.correction {
            merged.correction.clone_from(&later.merged.correction);
        }
        later.before = before;
        was = std::mem::replace(&mut later.merged, merged.clone());
        now = merged;
    }
    Some((was, now))
}

/// What [`Db::follow_folder`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Followed {
    /// How many paths were rewritten: none where there was nothing to follow.
    pub paths: usize,
    /// Rows that went into others (the row that is gone, and the one that took over
    /// what was done with it).
    pub merged: Vec<(TrackId, TrackId)>,
}

/// What [`Db::absorb_track_undoable`] changed (see [`Db::undo_absorb`]).
#[derive(Debug, Clone)]
pub struct AbsorbUndo {
    /// The row that took over, and the one that went.
    pub keep: TrackId,
    pub gone: TrackId,
    /// The plays of the row that went.
    gone_plays: u32,
    /// The rows that named the track that went.
    playlist_items: Vec<i64>,
    history: Vec<i64>,
    /// The print of the file that went (with the state of the file it is of).
    print: Option<(i64, u64, [u8; 16])>,
}

/// A track of a media server on the network, as stored (see `library::remote`).
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteRow {
    /// The row; the track's id in the app is its negative.
    pub id: i64,
    pub url: String,
    /// The server's name, for showing where the track is.
    pub server: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub track_no: Option<u32>,
    pub genre: String,
    pub duration_ms: u64,
    pub container: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: Option<u8>,
    pub file_size: u64,
    pub art_url: Option<String>,
    pub art_id: Option<String>,
    pub added_at: i64,
}

/// Columns filled from the file on disk (re-written on every rescan of a changed file).
const SCAN_COLS: [&str; 28] = [
    "root_id",
    "available",
    "title",
    "artist",
    "album_artist",
    "album",
    "album_key",
    "compilation",
    "disc_no",
    "track_no",
    "year",
    "genre",
    "duration_ms",
    "codec",
    "container",
    "sample_rate",
    "channels",
    "bit_depth",
    "bitrate_kbps",
    "file_size",
    "mtime_ns",
    "rg_track_gain",
    "rg_track_peak",
    "rg_album_gain",
    "rg_album_peak",
    "art_id",
    "art_from_folder",
    "credits",
];

/// Columns owned by the user's activity; only set when a row is first inserted.
const USER_COLS: [&str; 4] = ["favorite", "play_count", "last_played_at", "added_at"];

/// The columns a song's correction is kept in (see `model::Correction`): the texts,
/// then the numbers, each with the column that says that it is corrected. In the
/// order `row_to_track` and `write_correction` have them.
const FIX_TEXTS: [(&str, &str); 5] = [
    ("fix_title", "title"),
    ("fix_artist", "artist"),
    ("fix_album", "album"),
    ("fix_album_artist", "album_artist"),
    ("fix_genre", "genre"),
];
const FIX_NUMBERS: [(&str, &str, &str); 3] = [
    ("fix_year", "fix_year_set", "year"),
    ("fix_disc", "fix_disc_set", "disc_no"),
    ("fix_track", "fix_track_set", "track_no"),
];

/// The names of those columns, one after the other.
static FIX_COLS: LazyLock<String> = LazyLock::new(|| {
    let texts = FIX_TEXTS.iter().map(|(fix, _)| *fix);
    let numbers = FIX_NUMBERS.iter().flat_map(|(fix, set, _)| [*fix, *set]);
    texts.chain(numbers).collect::<Vec<_>>().join(", ")
});

/// Whether nothing of a song is corrected.
static NOTHING_FIXED: LazyLock<String> = LazyLock::new(|| {
    let texts = FIX_TEXTS.iter().map(|(fix, _)| format!("{fix} IS NULL"));
    let numbers = FIX_NUMBERS.iter().map(|(_, set, _)| format!("{set} = 0"));
    texts.chain(numbers).collect::<Vec<_>>().join(" AND ")
});

static SELECT_TRACKS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, path, {}, {}, m_track_gain, m_track_peak, m_album_gain, m_album_peak, \
         c_verdict, c_dr, c_true_peak, rating, {} \
         FROM tracks \
         LEFT JOIN loudness ON loudness.track_id = tracks.id \
         AND loudness.of_mtime_ns = tracks.mtime_ns AND loudness.of_file_size = tracks.file_size \
         LEFT JOIN checks ON checks.track_id = tracks.id \
         AND checks.of_mtime_ns = tracks.mtime_ns AND checks.of_file_size = tracks.file_size",
        SCAN_COLS.join(", "),
        USER_COLS.join(", "),
        *FIX_COLS
    )
});

static UPSERT_TRACK_SQL: LazyLock<String> = LazyLock::new(|| {
    let placeholders: Vec<String> = (1..=1 + SCAN_COLS.len() + USER_COLS.len())
        .map(|i| format!("?{i}"))
        .collect();
    let updates: Vec<String> = SCAN_COLS
        .iter()
        .map(|c| format!("{c} = excluded.{c}"))
        .collect();
    format!(
        "INSERT INTO tracks (path, {}, {}) VALUES ({}) \
         ON CONFLICT(path) DO UPDATE SET {} RETURNING id",
        SCAN_COLS.join(", "),
        USER_COLS.join(", "),
        placeholders.join(", "),
        updates.join(", ")
    )
});

static RELINK_TRACK_SQL: LazyLock<String> = LazyLock::new(|| {
    // ?1 = id of the row to update, ?2 = new path, ?3.. = file-derived columns.
    let cols = SCAN_COLS.join(", ");
    format!(
        "UPDATE tracks SET (path, {cols}) = (?2, {}) WHERE id = ?1",
        SCAN_COLS
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ")
    )
});

/// Errors from the storage layer.
#[derive(Debug)]
pub enum DbError {
    Sqlite(rusqlite::Error),
    Io(io::Error),
    /// The file was written by a newer version of the app; it is left untouched.
    NewerSchema {
        found: u32,
        supported: u32,
    },
    /// A migration failed. `restored` tells whether the upgrade was rolled back, leaving
    /// the database exactly as it was before (a backup copy is kept either way).
    MigrationFailed {
        from: u32,
        to: u32,
        message: String,
        restored: bool,
    },
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Sqlite(e) => write!(f, "database error: {e}"),
            DbError::Io(e) => write!(f, "database file error: {e}"),
            DbError::NewerSchema { found, supported } => write!(
                f,
                "the library database (schema v{found}) was created by a newer version of the app (this version supports up to v{supported})"
            ),
            DbError::MigrationFailed {
                from,
                to,
                message,
                restored,
            } => write!(
                f,
                "upgrading the library database from v{from} to v{to} failed ({message}); {}",
                if *restored {
                    "the database was left as it was"
                } else {
                    "the upgrade could not be rolled back; a copy of the previous database is kept next to it"
                }
            ),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DbError::Sqlite(e) => Some(e),
            DbError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError::Sqlite(e)
    }
}

impl From<io::Error> for DbError {
    fn from(e: io::Error) -> Self {
        DbError::Io(e)
    }
}

/// A row of the `roots` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRow {
    pub id: i64,
    pub path: PathBuf,
    pub last_scan_at: Option<i64>,
    /// See `SCHEMA_V2`: set while the folder's identity is in doubt.
    pub unconfirmed_after: Option<TrackId>,
}

/// A track row: the shared model type plus columns that are not part of it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTrack {
    pub track: Track,
    /// The file's compilation flag (input of the album identity; kept so album keys can be
    /// recomputed without re-reading files).
    pub compilation: bool,
    /// `track.art_id` refers to an image file in the track's folder, not to a picture
    /// embedded in the audio file.
    pub art_from_folder: bool,
    /// What the listener corrected of the song in the library, as the database has
    /// it (`Some`, maybe empty); `None` for a row that was not read from the
    /// database (made of a scanned file), which says nothing of it. `track` holds
    /// what the file says either way.
    pub correction: Option<Correction>,
}

/// Result of [`Db::open`].
pub struct Opened {
    pub db: Db,
    /// Where an unusable database file was moved to, if that happened.
    pub recovered_corrupt_db: Option<PathBuf>,
    /// The copy that took the place of the unusable file, if there was a sound one:
    /// when it was made (Unix seconds; see `storage::backups`).
    pub restored_from: Option<i64>,
    /// Schema version the existing database was upgraded from, if it was upgraded.
    pub migrated_from: Option<u32>,
}

/// Connection to the library database.
pub struct Db {
    conn: Connection,
    /// The prints kept are of a newer way of making them than this build's (a newer
    /// build had the library before: see [`Db::keep_prints_of`]). They are left as they
    /// are for that build, and not used here: compared with a print made here they
    /// would tell the same file for another.
    prints_foreign: bool,
    /// The database keeps what the listener corrected of songs (`SCHEMA_V10`, `SCHEMA_V11`):
    /// only not one that tests open at an older version.
    corrections_kept: bool,
    /// The rows that went into others and can be there again (see
    /// [`Db::absorb_track_undoable`]), in the order in which they went; and those that
    /// went into the same rows after them, for good.
    merges: Vec<Merge>,
}

type SqlResult<T> = rusqlite::Result<T>;

/// A track whose album key is made of its path: its id, its path, the album's title,
/// whether it is of a compilation, and the key it has.
pub type FolderKeyed = (TrackId, PathBuf, String, bool, u64);

/// A track the listener put on another album: its id, its path, the album's title and
/// artist as they are shown, and whether it is of a compilation.
pub type CorrectedAlbum = (TrackId, PathBuf, String, String, bool);

impl Db {
    /// Opens (creating or upgrading as needed) the database at `path`.
    pub fn open(path: &Path) -> Result<Opened, DbError> {
        Self::open_with_migrations(path, MIGRATIONS)
    }

    /// Like [`Db::open`] with an explicit migration list (used by tests to simulate
    /// future schema versions and failing upgrades).
    pub fn open_with_migrations(path: &Path, migrations: &[&str]) -> Result<Opened, DbError> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }

        let mut recovered_corrupt_db = None;
        let mut restored_from = None;
        let conn = if path.exists() {
            match open_checked(path) {
                Ok(conn) => conn,
                // Only a file that SQLite itself calls damaged is replaced. Anything else
                // (disk full, I/O error, permissions, a lock) says nothing about the
                // data: the file is left exactly as it is and the error is reported.
                Err(err) if is_corruption(&err) => {
                    tracing::warn!(error = %err, "library database is corrupt; moving it aside");
                    // The newest sound copy of it takes its place, where there is one
                    // (got ready before the damaged file goes: a run that ends in
                    // between must not find the place empty and begin a new library).
                    let latest = u32::try_from(migrations.len()).unwrap_or(u32::MAX);
                    let ready = super::backups::ready_to_take_the_place(path, latest);
                    recovered_corrupt_db = Some(move_aside(path)?);
                    if let Some((ready, made_at)) = ready {
                        fs::rename(&ready, path)?;
                        restored_from = Some(made_at);
                        tracing::warn!(made_at, "a copy of the library took its place");
                    }
                    open_checked(path)?
                }
                Err(err) => return Err(DbError::Sqlite(err)),
            }
        } else {
            open_checked(path)?
        };

        let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let latest = u32::try_from(migrations.len()).unwrap_or(u32::MAX);
        if version > latest {
            return Err(DbError::NewerSchema {
                found: version,
                supported: latest,
            });
        }

        let mut migrated_from = None;
        if version < latest {
            let fresh = version == 0 && !has_user_tables(&conn)?;
            // The upgrade runs as one transaction that holds the write lock from its
            // first statement: no other connection (a second process, the library tool)
            // can write while it runs, and if any step fails the file is exactly as it
            // was. Nothing is ever restored by replacing files, which would pull the
            // database out from under a connection that has it open.
            // (A dropped connection rolls back whatever is open, so the early returns
            // below leave the file as it was too.)
            if fresh {
                conn.execute_batch("BEGIN IMMEDIATE")?;
            } else {
                backup_and_lock(&conn, path, version)?;
            }
            // Re-read under the lock: another process may have upgraded meanwhile.
            let locked_version: u32 =
                conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if locked_version > latest {
                return Err(DbError::NewerSchema {
                    found: locked_version,
                    supported: latest,
                });
            }
            for (index, sql) in migrations.iter().enumerate().skip(locked_version as usize) {
                let target = u32::try_from(index + 1).unwrap_or(u32::MAX);
                if let Err(err) = apply_migration(&conn, sql, target) {
                    // Some errors (a full disk, an I/O error) make SQLite roll back by
                    // itself; then there is nothing left to roll back.
                    let restored = conn.is_autocommit()
                        || {
                            match conn.execute_batch("ROLLBACK") {
                                Ok(()) => true,
                                Err(rollback_err) => {
                                    tracing::error!(error = %rollback_err, "could not roll back the database upgrade");
                                    false
                                }
                            }
                        };
                    return Err(DbError::MigrationFailed {
                        from: locked_version,
                        to: target,
                        message: err.to_string(),
                        restored,
                    });
                }
            }
            conn.execute_batch("COMMIT")?;
            if !fresh && locked_version < latest {
                migrated_from = Some(locked_version);
                tracing::info!(
                    from = locked_version,
                    to = latest,
                    "library database upgraded"
                );
            }
        }

        // (Not when the database had to be replaced: its copies are then all there
        // is of the library.)
        if recovered_corrupt_db.is_none() {
            prune_backups(path);
        }
        Ok(Opened {
            db: Db {
                conn,
                prints_foreign: false,
                corrections_kept: migrations.len() >= 11,
                merges: Vec::new(),
            },
            recovered_corrupt_db,
            restored_from,
            migrated_from,
        })
    }

    /// Current schema version.
    pub fn schema_version(&self) -> SqlResult<u32> {
        self.conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
    }

    /// Flushes the write-ahead log into the main database file.
    pub fn checkpoint(&self) -> SqlResult<()> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
    }

    // ---- roots ---------------------------------------------------------------------

    pub fn roots(&self) -> SqlResult<Vec<RootRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path, last_scan_at, unconfirmed_after FROM roots ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok(RootRow {
                id: row.get(0)?,
                path: blob_to_path(row.get(1)?),
                last_scan_at: row.get(2)?,
                unconfirmed_after: row.get(3)?,
            })
        })?;
        rows.collect()
    }

    pub fn insert_root(&self, path: &Path) -> SqlResult<i64> {
        self.conn.execute(
            "INSERT INTO roots (path) VALUES (?1)",
            params![path_to_blob(path)],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Deletes a root and (by cascade) its tracks. Returns false if it did not exist.
    /// Deletes a music folder together with its tracks (and, with them, what refers to
    /// them: playlist entries, history, measurements). All of it or nothing: if any
    /// part fails, the folder and every one of its tracks are still there, favourites
    /// and playlist entries included.
    pub fn delete_root_with_tracks(&mut self, id: i64) -> SqlResult<bool> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM tracks WHERE root_id = ?1", params![id])?;
        let n = tx.execute("DELETE FROM roots WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn set_root_unconfirmed(&self, id: i64, after: Option<TrackId>) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE roots SET unconfirmed_after = ?2 WHERE id = ?1",
            params![id, after],
        )?;
        Ok(())
    }

    pub fn set_root_scanned(&self, id: i64, unix_secs: i64) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE roots SET last_scan_at = ?2 WHERE id = ?1",
            params![id, unix_secs],
        )?;
        Ok(())
    }

    // ---- tracks --------------------------------------------------------------------

    pub fn load_tracks(&self) -> SqlResult<Vec<StoredTrack>> {
        let mut stmt = self.conn.prepare(&SELECT_TRACKS_SQL)?;
        let rows = stmt.query_map([], row_to_track)?;
        rows.collect()
    }

    pub fn get_track(&self, id: TrackId) -> SqlResult<Option<StoredTrack>> {
        track_on(&self.conn, id)
    }

    /// Inserts the given tracks, or refreshes the file-derived columns of existing rows
    /// with the same path (keeping id, favourite, play counts and date added). `track.id`
    /// is ignored. Returns the row ids in input order. All rows go in one transaction.
    pub fn upsert_tracks(&mut self, rows: &[StoredTrack]) -> SqlResult<Vec<TrackId>> {
        let tx = self.conn.transaction()?;
        let mut ids = Vec::with_capacity(rows.len());
        {
            let mut stmt = tx.prepare_cached(&UPSERT_TRACK_SQL)?;
            for row in rows {
                let t = &row.track;
                let id: TrackId = stmt.query_row(
                    params![
                        path_to_blob(&t.path),
                        t.root_id,
                        t.available,
                        t.title,
                        t.artist,
                        t.album_artist,
                        t.album,
                        t.album_key.cast_signed(),
                        row.compilation,
                        t.disc_no,
                        t.track_no,
                        t.year,
                        t.genre,
                        to_i64(t.duration_ms),
                        t.codec,
                        t.container,
                        t.sample_rate,
                        t.channels,
                        t.bit_depth,
                        t.bitrate_kbps,
                        to_i64(t.file_size),
                        t.mtime_ns,
                        t.replaygain.track_gain_db.map(f64::from),
                        t.replaygain.track_peak.map(f64::from),
                        t.replaygain.album_gain_db.map(f64::from),
                        t.replaygain.album_peak.map(f64::from),
                        t.art_id,
                        row.art_from_folder,
                        credits_to_text(t),
                        t.favorite,
                        t.play_count,
                        t.last_played_at,
                        t.added_at,
                    ],
                    |r| r.get(0),
                )?;
                ids.push(id);
            }
            // What the listener corrected and the file now says itself is no
            // correction any more.
            if self.corrections_kept {
                let mut settled = tx.prepare_cached(&SETTLE_CORRECTIONS_SQL)?;
                for id in &ids {
                    settled.execute(params![id])?;
                }
            }
        }
        tx.commit()?;
        Ok(ids)
    }

    /// Sets what the listener corrected of songs in the library (see
    /// `model::Correction`; an empty one takes the correction away), all or none.
    /// Returns each song's compilation flag, `None` for a song that is not there.
    pub fn set_corrections(
        &mut self,
        corrections: &[(TrackId, Correction)],
    ) -> SqlResult<Vec<Option<bool>>> {
        let tx = self.conn.transaction()?;
        let flags = set_corrections_in(&tx, corrections)?;
        tx.commit()?;
        Ok(flags)
    }

    /// Deletes track rows; playlist items, history and queue rows follow by cascade.
    pub fn delete_tracks(&mut self, ids: &[TrackId]) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM tracks WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id])?;
            }
        }
        tx.commit()
    }

    /// Deletes track rows as [`Self::delete_tracks`] does and writes down the files
    /// they were of (`removed_files`), all or nothing: a song that was removed and not
    /// written down would be back with the next scan of its folder.
    pub fn delete_tracks_remembering(&mut self, tracks: &[(TrackId, PathBuf)]) -> SqlResult<()> {
        if tracks.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut remember =
                tx.prepare_cached("INSERT OR IGNORE INTO removed_files (path) VALUES (?1)")?;
            let mut delete = tx.prepare_cached("DELETE FROM tracks WHERE id = ?1")?;
            for (id, path) in tracks {
                remember.execute(params![path_to_blob(path).as_ref()])?;
                delete.execute(params![id])?;
            }
        }
        tx.commit()
    }

    /// The files whose songs were removed from the library by the user.
    /// Notes a file as removed from the library (see [`Db::delete_tracks_remembering`])
    /// whose row is gone already.
    pub fn remember_removed_file(&self, path: &Path) -> SqlResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO removed_files (path) VALUES (?1)",
            params![path_to_blob(path).as_ref()],
        )?;
        Ok(())
    }

    pub fn removed_files(&self) -> SqlResult<Vec<PathBuf>> {
        let mut stmt = self.conn.prepare("SELECT path FROM removed_files")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        rows.map(|blob| blob.map(blob_to_path)).collect()
    }

    /// Takes files off the list of removed ones (they were added again, are gone, or
    /// their folder is no music folder any more).
    pub fn forget_removed_files(&mut self, paths: &[PathBuf]) -> SqlResult<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM removed_files WHERE path = ?1")?;
            for path in paths {
                stmt.execute(params![path_to_blob(path).as_ref()])?;
            }
        }
        tx.commit()
    }

    /// Deletes those of the given tracks that the user does not refer to: not a
    /// favourite and not in any playlist. Returns the ids that were deleted. The check
    /// and the delete are one statement, so a track that became referenced in the
    /// meantime is never removed.
    pub fn delete_unreferenced_tracks(&mut self, ids: &[TrackId]) -> SqlResult<Vec<TrackId>> {
        let mut deleted = Vec::new();
        if ids.is_empty() {
            return Ok(deleted);
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM tracks WHERE id = ?1 AND favorite = 0 AND rating = 0 \
                 AND NOT EXISTS (SELECT 1 FROM playlist_items WHERE track_id = ?1)",
            )?;
            for &id in ids {
                if stmt.execute(params![id])? > 0 {
                    deleted.push(id);
                }
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn set_tracks_available(&mut self, ids: &[TrackId], available: bool) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("UPDATE tracks SET available = ?2 WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id, available])?;
            }
        }
        tx.commit()
    }

    pub fn set_root_available(&self, root_id: i64, available: bool) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE tracks SET available = ?2 WHERE root_id = ?1",
            params![root_id, available],
        )?;
        Ok(())
    }

    /// Marks unchanged files as present and assigns them to `root_id` (used when a file
    /// that was registered individually turns out to live under a music folder, and when
    /// a previously missing file is back).
    pub fn adopt_tracks(&mut self, ids: &[TrackId], root_id: Option<i64>) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("UPDATE tracks SET available = 1, root_id = ?2 WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id, root_id])?;
            }
        }
        tx.commit()
    }

    /// Changes the stored path (and the album identity that depends on it) of a track
    /// whose file is the same, e.g. when an individually registered file turns out to
    /// live under a music folder that spells the path differently. Returns false if the
    /// track does not exist or another row already has that path.
    pub fn move_track(&self, id: TrackId, path: &Path, album_key: u64) -> SqlResult<bool> {
        let n = self.conn.execute(
            "UPDATE OR IGNORE tracks SET path = ?2, album_key = ?3 WHERE id = ?1",
            params![id, path_to_blob(path), album_key.cast_signed()],
        )?;
        Ok(n > 0)
    }

    /// Sets the artwork of tracks: `(track id, artwork id, artwork is a folder image)`.
    pub fn set_tracks_art(&mut self, changes: &[(TrackId, Option<String>, bool)]) -> SqlResult<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE tracks SET art_id = ?2, art_from_folder = ?3 WHERE id = ?1",
            )?;
            for (id, art_id, from_folder) in changes {
                stmt.execute(params![id, art_id, from_folder])?;
            }
        }
        tx.commit()
    }

    /// The tracks of a music folder that hold something of the listener's: a
    /// favourite, a rating, plays, a place in a playlist or in the queue, the place
    /// left off in a long track, a detail that was corrected.
    pub fn marked_tracks_of_root(&self, root_id: i64) -> SqlResult<Vec<TrackId>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id FROM tracks WHERE root_id = ?1 AND (favorite != 0 OR rating != 0 \
                 OR play_count > 0 \
                 OR EXISTS (SELECT 1 FROM playlist_items WHERE track_id = tracks.id) \
                 OR EXISTS (SELECT 1 FROM queue WHERE track_id = tracks.id) \
                 OR EXISTS (SELECT 1 FROM resume_points WHERE track_id = tracks.id) \
                 OR NOT ({}))",
            *NOTHING_FIXED
        ))?;
        let ids = stmt.query_map(params![root_id], |row| row.get(0))?;
        ids.collect()
    }

    /// Makes row `keep` point at the file described by row `take` (path and every
    /// file-derived column) and deletes row `take`. Id, favourite, play counts, history
    /// and playlist membership of `keep` are preserved, and the playlist entries, queue
    /// entries and history of `take` are moved over to `keep` instead of being lost with
    /// it. Returns the updated row.
    pub fn relink_track(&mut self, keep: TrackId, take: TrackId) -> SqlResult<Option<StoredTrack>> {
        let Some(source) = self.get_track(take)? else {
            return Ok(None);
        };
        let Some(target) = self.get_track(keep)? else {
            return Ok(None);
        };
        let states = self.states_before(&target, &source, false)?;
        let tx = self.conn.transaction()?;
        for table in ["playlist_items", "queue", "history"] {
            tx.execute(
                &format!("UPDATE {table} SET track_id = ?1 WHERE track_id = ?2"),
                params![keep, take],
            )?;
        }
        hand_resume_point(&tx, keep, take)?;
        hand_correction(&tx, keep, "tracks", take)?;
        tx.execute("DELETE FROM tracks WHERE id = ?1", params![take])?;
        let s = &source.track;
        tx.execute(
            &RELINK_TRACK_SQL,
            params![
                keep,
                path_to_blob(&s.path),
                s.root_id,
                s.available,
                s.title,
                s.artist,
                s.album_artist,
                s.album,
                s.album_key.cast_signed(),
                source.compilation,
                s.disc_no,
                s.track_no,
                s.year,
                s.genre,
                to_i64(s.duration_ms),
                s.codec,
                s.container,
                s.sample_rate,
                s.channels,
                s.bit_depth,
                s.bitrate_kbps,
                to_i64(s.file_size),
                s.mtime_ns,
                s.replaygain.track_gain_db.map(f64::from),
                s.replaygain.track_peak.map(f64::from),
                s.replaygain.album_gain_db.map(f64::from),
                s.replaygain.album_peak.map(f64::from),
                s.art_id,
                source.art_from_folder,
                credits_to_text(s),
            ],
        )?;
        // (What was corrected and the file says itself now is no correction any more.)
        tx.execute(&SETTLE_CORRECTIONS_SQL, params![keep])?;
        // Whatever the user did with the short-lived row carries over.
        let last_played = match (target.track.last_played_at, s.last_played_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        tx.execute(
            "UPDATE tracks SET favorite = ?2, play_count = ?3, last_played_at = ?4, \
             rating = CASE WHEN rating = 0 THEN ?5 ELSE rating END WHERE id = ?1",
            params![
                keep,
                target.track.favorite || s.favorite,
                target.track.play_count.saturating_add(s.play_count),
                last_played,
                s.rating,
            ],
        )?;
        tx.commit()?;
        // (The song was added when it was: the row of its file has no say in that.)
        let states = states.map(|(before, brought)| {
            let added_at = before.added_at;
            (
                before,
                KeptState {
                    added_at,
                    ..brought
                },
            )
        });
        self.merged_into(keep, take, states, true)
    }

    /// What the two rows of a merge have before it, where a merge into the same row may
    /// yet be undone (`undoable`: this one).
    fn states_before(
        &self,
        keep: &StoredTrack,
        gone: &StoredTrack,
        undoable: bool,
    ) -> SqlResult<Option<(KeptState, KeptState)>> {
        if !undoable && !self.merges.iter().any(|m| m.keep == keep.track.id) {
            return Ok(None);
        }
        let of = |row| KeptState::of(&self.conn, row);
        Ok(Some((of(keep)?, of(gone)?)))
    }

    /// Row `gone` went into row `keep`, which is returned; `states`: what they had, to be
    /// noted (see [`Self::states_before`]).
    fn merged_into(
        &mut self,
        keep: TrackId,
        gone: TrackId,
        states: Option<(KeptState, KeptState)>,
        corrections: bool,
    ) -> SqlResult<Option<StoredTrack>> {
        let Some(row) = self.get_track(keep)? else {
            return Ok(None);
        };
        if let Some((before, brought)) = states {
            let merged = KeptState::of(&self.conn, &row)?;
            self.merges.retain(|merge| merge.gone != gone);
            self.merges.push(Merge {
                keep,
                gone,
                before,
                brought,
                corrections,
                merged,
            });
        }
        Ok(Some(row))
    }

    /// Row `keep` takes over what the listener did with row `gone` (favourite, rating,
    /// plays, the earlier of the two dates added, its places in playlists, in the
    /// queue and in the history, the place left off in it where that is the later
    /// one), and row `gone` is deleted. `keep` stays the file it
    /// is, under its own id: for a track whose file is gone while the same file is in
    /// the library as another track, which may be the one that is playing. Returns
    /// the row that is kept.
    pub fn absorb_track(&mut self, keep: TrackId, gone: TrackId) -> SqlResult<Option<StoredTrack>> {
        self.absorb(keep, gone, true, false)
    }

    /// [`Db::absorb_track`]; `corrections`: whether what was corrected of row `gone` goes
    /// over with the rest; `undoable`: whether it may be undone.
    fn absorb(
        &mut self,
        keep: TrackId,
        gone: TrackId,
        corrections: bool,
        undoable: bool,
    ) -> SqlResult<Option<StoredTrack>> {
        let Some(source) = self.get_track(gone)? else {
            return Ok(None);
        };
        let Some(target) = self.get_track(keep)? else {
            return Ok(None);
        };
        let states = self.states_before(&target, &source, undoable)?;
        // (A savepoint: this is done as a part of more, too. See `Db::whole`.)
        let tx = self.conn.savepoint()?;
        for table in ["playlist_items", "queue", "history"] {
            tx.execute(
                &format!("UPDATE {table} SET track_id = ?1 WHERE track_id = ?2"),
                params![keep, gone],
            )?;
        }
        hand_resume_point(&tx, keep, gone)?;
        // What the listener corrected of the song that goes goes with it, where the
        // row that stays has nothing corrected of its own; but not what the file of
        // that row says itself: kept, it would be laid over the tag that file is given
        // next, which nobody corrected.
        if corrections {
            hand_correction(&tx, keep, "tracks", gone)?;
            tx.execute(&SETTLE_CORRECTIONS_SQL, params![keep])?;
        }
        tx.execute("DELETE FROM tracks WHERE id = ?1", params![gone])?;
        let s = &source.track;
        let last_played = match (target.track.last_played_at, s.last_played_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        tx.execute(
            "UPDATE tracks SET favorite = ?2, play_count = ?3, last_played_at = ?4, \
             rating = CASE WHEN rating = 0 THEN ?5 ELSE rating END, \
             added_at = MIN(added_at, ?6) WHERE id = ?1",
            params![
                keep,
                target.track.favorite || s.favorite,
                target.track.play_count.saturating_add(s.play_count),
                last_played,
                s.rating,
                s.added_at,
            ],
        )?;
        tx.commit()?;
        self.merged_into(keep, gone, states, corrections)
    }

    /// [`Db::absorb_track`], remembering what it changes so that it can be changed
    /// back ([`Db::undo_absorb`]) for as long as this connection is open: for a link
    /// the listener made by hand, who may have chosen the wrong file. The row that
    /// goes is kept aside whole, with what was measured and checked of its file (in
    /// tables of this connection only).
    pub fn absorb_track_undoable(
        &mut self,
        keep: TrackId,
        gone: TrackId,
    ) -> SqlResult<Option<(StoredTrack, AbsorbUndo)>> {
        self.absorb_undoable(keep, gone, false)
    }

    /// [`Db::absorb_track_undoable`] for a copy that is taken out of the library while
    /// its file is there. Unlike a file that was moved, row `keep` is another file with
    /// tags of its own: what was corrected of the copy goes over only where both files
    /// say the same of all that was corrected (corrected to another album, the copy
    /// would otherwise take a song along that is on its album rightly).
    pub fn fold_track_undoable(
        &mut self,
        keep: TrackId,
        gone: TrackId,
    ) -> SqlResult<Option<(StoredTrack, AbsorbUndo)>> {
        self.absorb_undoable(keep, gone, true)
    }

    fn absorb_undoable(
        &mut self,
        keep: TrackId,
        gone: TrackId,
        copy: bool,
    ) -> SqlResult<Option<(StoredTrack, AbsorbUndo)>> {
        let (Some(source), Some(target)) = (self.get_track(gone)?, self.get_track(keep)?) else {
            return Ok(None);
        };
        let corrections = !copy
            || source.correction.as_ref().is_none_or(|correction| {
                let (one, other) = (FileText::of(&source.track), FileText::of(&target.track));
                correction.corrects_alike(&one, &other)
            });
        for (aside, table, track) in KEPT_ASIDE {
            self.conn.execute_batch(&format!(
                "CREATE TEMP TABLE IF NOT EXISTS {aside} AS SELECT * FROM {table} WHERE 0"
            ))?;
            self.conn.execute(
                &format!("DELETE FROM temp.{aside} WHERE {track} = ?1"),
                params![gone],
            )?;
            self.conn.execute(
                &format!("INSERT INTO temp.{aside} SELECT * FROM {table} WHERE {track} = ?1"),
                params![gone],
            )?;
        }
        let ids = |conn: &Connection, table: &str| -> SqlResult<Vec<i64>> {
            let mut stmt = conn.prepare(&format!("SELECT id FROM {table} WHERE track_id = ?1"))?;
            let rows = stmt.query_map(params![gone], |row| row.get(0))?;
            rows.collect()
        };
        let playlist_items = ids(&self.conn, "playlist_items")?;
        let history = ids(&self.conn, "history")?;
        let print = self.print_of(gone)?;
        let Some(kept) = self.absorb(keep, gone, corrections, true)? else {
            return Ok(None);
        };
        let undo = AbsorbUndo {
            keep,
            gone,
            gone_plays: source.track.play_count,
            playlist_items,
            history,
            print: print.map(|print| (source.track.mtime_ns, source.track.file_size, print)),
        };
        Ok(Some((kept, undo)))
    }

    /// Changes back what [`Db::absorb_track_undoable`] changed: the row that went is
    /// there again under its own id, with its places in playlists and its plays, and
    /// the row that took them over is as it was. What the listener did with that row
    /// since (played it, gave it stars) stays. Returns the two rows (the one that is
    /// back first); `None` when there is nothing to change back (the row that went
    /// is there, the other one is not, or this connection was not the one).
    ///
    /// Where the file that went has come back since and a scan took it in as a row
    /// of its own (its path is that row's now), what was done with the song goes to
    /// that row, which is then the one returned first: the song is its file again.
    /// Nothing is changed back (`None`) where the row that stays is the one at that
    /// path now (the file it was linked to was moved to where the song's file was:
    /// the song is that file, with what was done with it), or where the song's music
    /// folder has left the library since (its songs went with it).
    pub fn undo_absorb(
        &mut self,
        undo: &AbsorbUndo,
    ) -> SqlResult<Option<(StoredTrack, StoredTrack)>> {
        let (keep, gone) = (undo.keep, undo.gone);
        let kept_aside: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_temp_master WHERE name = 'gone_tracks'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !kept_aside || self.get_track(gone)?.is_some() {
            return Ok(None);
        }
        let Some(now) = self.get_track(keep)? else {
            return Ok(None);
        };
        // The row that holds the file of the one that went now, if one does.
        let returned: Option<TrackId> = self
            .conn
            .query_row(
                "SELECT t.id FROM tracks t JOIN temp.gone_tracks g ON g.path = t.path \
                 WHERE g.id = ?1",
                params![gone],
                |row| row.get(0),
            )
            .optional()?;
        if returned == Some(keep) {
            return Ok(None);
        }
        let folder_gone: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM temp.gone_tracks g WHERE g.id = ?1 \
               AND g.root_id IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM roots r WHERE r.id = g.root_id))",
            params![gone],
            |row| row.get(0),
        )?;
        if returned.is_none() && folder_gone {
            return Ok(None);
        }
        // (Noted once it is written.)
        let mut merges = self.merges.clone();
        let brought = (merges.iter())
            .find(|merge| merge.gone == gone)
            .and_then(|merge| merge.brought.resume);
        let Some((was, without)) = unmerge(&mut merges, keep, gone) else {
            return Ok(None);
        };
        let is = KeptState::of(&self.conn, &now)?;
        let tx = self.conn.transaction()?;
        let back = match returned {
            Some(returned) => {
                // What the song had, added to what the row that came has (that row
                // may have been played or starred since it came).
                let had: (bool, u32, Option<i64>, u8, i64) = tx.query_row(
                    "SELECT favorite, play_count, last_played_at, rating, added_at \
                     FROM temp.gone_tracks WHERE id = ?1",
                    params![gone],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )?;
                let (favorite, plays, last_played_at, rating, added_at) = had;
                tx.execute(
                    "UPDATE tracks SET favorite = (favorite OR ?2), \
                       play_count = play_count + ?3, \
                       last_played_at = CASE WHEN last_played_at IS NULL THEN ?4 \
                         WHEN ?4 IS NULL THEN last_played_at \
                         ELSE MAX(last_played_at, ?4) END, \
                       rating = CASE WHEN rating = 0 THEN ?5 ELSE rating END, \
                       added_at = MIN(added_at, ?6) \
                     WHERE id = ?1",
                    params![returned, favorite, plays, last_played_at, rating, added_at],
                )?;
                hand_correction(&tx, returned, "temp.gone_tracks", gone)?;
                tx.execute(&SETTLE_CORRECTIONS_SQL, params![returned])?;
                returned
            }
            None => {
                let inserted = tx.execute(
                    "INSERT INTO tracks SELECT * FROM temp.gone_tracks WHERE id = ?1",
                    params![gone],
                )?;
                if inserted == 0 {
                    return Ok(None);
                }
                gone
            }
        };
        for (table, rows) in [
            ("playlist_items", &undo.playlist_items),
            ("history", &undo.history),
        ] {
            let mut stmt = tx.prepare(&format!(
                "UPDATE {table} SET track_id = ?1 WHERE id = ?2 AND track_id = ?3"
            ))?;
            for row in rows {
                stmt.execute(params![back, row, keep])?;
            }
        }
        // Of the row that stays, what the merge made of it goes back to what it was
        // (with what was merged into it after that one); what was changed since stays as
        // it is now.
        let left = is.had_it_been(&was, &without);
        tx.execute(
            "UPDATE tracks SET favorite = ?2, play_count = ?3, last_played_at = ?4, \
             rating = ?5, added_at = ?6 WHERE id = ?1",
            params![
                keep,
                left.favorite,
                now.track.play_count.saturating_sub(undo.gone_plays),
                left.last_played_at,
                left.rating,
                left.added_at,
            ],
        )?;
        if left.correction != is.correction {
            write_correction(&tx, keep, &left.correction)?;
            tx.execute(&SETTLE_CORRECTIONS_SQL, params![keep])?;
        }
        // The place left off in the song is the song's again (a row that came with a
        // place of its own keeps that one).
        tx.execute(
            "INSERT OR IGNORE INTO resume_points (track_id, position_ms, saved_at) \
             SELECT ?1, ?2, ?3 WHERE ?2 IS NOT NULL",
            params![back, brought.map(|r| r.0), brought.map(|r| r.1)],
        )?;
        if left.resume != is.resume {
            tx.execute(
                "DELETE FROM resume_points WHERE track_id = ?1",
                params![keep],
            )?;
            tx.execute(
                "INSERT INTO resume_points (track_id, position_ms, saved_at) \
                 SELECT ?1, ?2, ?3 WHERE ?2 IS NOT NULL",
                params![keep, left.resume.map(|r| r.0), left.resume.map(|r| r.1)],
            )?;
        }
        // (A row that came is of its own file: a print of it is made when it is due, and
        // it is measured and checked when that is asked for.)
        if returned.is_none() {
            if let Some((mtime_ns, file_size, print)) = &undo.print {
                tx.execute(
                    "INSERT OR REPLACE INTO prints (track_id, of_mtime_ns, of_file_size, print) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![gone, mtime_ns, file_size.cast_signed(), print.as_slice()],
                )?;
            }
            for table in ["loudness", "checks"] {
                tx.execute(
                    &format!(
                        "INSERT INTO {table} SELECT * FROM temp.gone_{table} WHERE track_id = ?1"
                    ),
                    params![gone],
                )?;
            }
        }
        for (aside, _, track) in KEPT_ASIDE {
            tx.execute(
                &format!("DELETE FROM temp.{aside} WHERE {track} = ?1"),
                params![gone],
            )?;
        }
        // (Read before the commit: once it is made, an error must not say that
        // nothing was changed.)
        let rows = track_on(&tx, back)?.zip(track_on(&tx, keep)?);
        tx.commit()?;
        self.merges = merges;
        Ok(rows)
    }

    /// The tracks whose files are there and have this print (see
    /// [`Db::set_prints`]): the files that hold the same audio at their start.
    pub fn tracks_with_print(&self, print: &[u8; 16]) -> SqlResult<Vec<TrackId>> {
        if self.prints_foreign {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.track_id FROM prints p JOIN tracks t ON t.id = p.track_id \
             WHERE p.print = ?1 AND t.available = 1 \
               AND p.of_mtime_ns = t.mtime_ns AND p.of_file_size = t.file_size",
        )?;
        let rows = stmt.query_map(params![print.as_slice()], |row| row.get(0))?;
        rows.collect()
    }

    /// Stores what was measured for tracks, replacing earlier measurements. Each entry
    /// names the state of the file it was measured from. Tracks that no longer exist
    /// are skipped.
    pub fn set_loudness(&mut self, rows: &[(TrackId, i64, u64, ReplayGainTags)]) -> SqlResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO loudness \
                 (track_id, of_mtime_ns, of_file_size, m_track_gain, m_track_peak, \
                  m_album_gain, m_album_peak) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1)",
            )?;
            for (id, mtime_ns, file_size, values) in rows {
                stmt.execute(params![
                    id,
                    mtime_ns,
                    file_size.cast_signed(),
                    f64::from(values.track_gain_db.unwrap_or(0.0)),
                    f64::from(values.track_peak.unwrap_or(0.0)),
                    values.album_gain_db.map(f64::from),
                    values.album_peak.map(f64::from),
                ])?;
            }
        }
        tx.commit()
    }

    /// Keeps the prints if they were made the way `version` names (see
    /// `audio::decoder::PRINT_VERSION`). Prints of an older way are forgotten, to be
    /// made anew (those of songs whose files are gone cannot be: such songs are told by
    /// size, length and tags alone from then on). Prints of a newer way (a newer build
    /// had the library) are left for that build and not used here. Prints kept before
    /// the way was written down are of the first way. True when they were forgotten.
    pub fn keep_prints_of(&mut self, version: u32) -> SqlResult<bool> {
        let written = self.kv_get(PRINT_VERSION_KEY)?;
        let kept: u32 = written
            .as_deref()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        if kept > version {
            self.prints_foreign = true;
            return Ok(false);
        }
        let forgotten = kept < version;
        if forgotten {
            self.conn.execute("DELETE FROM prints", [])?;
        }
        if forgotten || written.is_none() {
            self.kv_set(PRINT_VERSION_KEY, &version.to_string())?;
        }
        Ok(forgotten)
    }

    /// The files that are there and have no print of the state they are in, in the
    /// order of their tracks from the one after `after`, at most `limit` of them:
    /// `(track, path, modification time, size)`.
    pub fn tracks_without_print(
        &self,
        after: TrackId,
        limit: usize,
    ) -> SqlResult<Vec<(TrackId, PathBuf, i64, u64)>> {
        if self.prints_foreign {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT t.id, t.path, t.mtime_ns, t.file_size FROM tracks t \
             LEFT JOIN prints p ON p.track_id = t.id \
             WHERE t.id > ?1 AND t.available = 1 AND (p.track_id IS NULL \
                 OR p.of_mtime_ns != t.mtime_ns OR p.of_file_size != t.file_size) \
             ORDER BY t.id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after, to_i64(limit as u64)], |row| {
            Ok((
                row.get::<_, TrackId>(0)?,
                blob_to_path(row.get(1)?),
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?.cast_unsigned(),
            ))
        })?;
        rows.collect()
    }

    /// Stores prints, each of the state of the file it was made of (`None`: none could
    /// be made of that state). Rows of tracks that no longer exist are skipped.
    pub fn set_prints(&mut self, rows: &[(TrackId, i64, u64, Option<[u8; 16]>)]) -> SqlResult<()> {
        if rows.is_empty() || self.prints_foreign {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO prints (track_id, of_mtime_ns, of_file_size, print) \
                 SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1)",
            )?;
            for (id, mtime_ns, file_size, print) in rows {
                stmt.execute(params![
                    id,
                    mtime_ns,
                    file_size.cast_signed(),
                    print.as_ref().map(|print| print.as_slice()),
                ])?;
            }
        }
        tx.commit()
    }

    /// The print of the track's file as the track describes it (the print of an
    /// earlier state of the file is none).
    pub fn print_of(&self, id: TrackId) -> SqlResult<Option<[u8; 16]>> {
        if self.prints_foreign {
            return Ok(None);
        }
        let found: Option<Option<Vec<u8>>> = self
            .conn
            .prepare_cached(
                "SELECT p.print FROM prints p JOIN tracks t ON t.id = p.track_id \
                 WHERE p.track_id = ?1 AND p.of_mtime_ns = t.mtime_ns \
                   AND p.of_file_size = t.file_size",
            )?
            .query_row(params![id], |row| row.get(0))
            .optional()?;
        Ok(found.flatten().and_then(|bytes| bytes.try_into().ok()))
    }

    /// Forgets everything that was measured.
    /// Stores file check results, each for the state of the file it was made of. Rows of
    /// tracks that no longer exist are skipped.
    pub fn set_checks(
        &mut self,
        rows: &[(TrackId, i64, u64, FileCheck)],
        unix_secs: i64,
    ) -> SqlResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO checks \
                 (track_id, of_mtime_ns, of_file_size, c_verdict, c_dr, c_true_peak, checked_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1)",
            )?;
            for (id, mtime_ns, file_size, check) in rows {
                stmt.execute(params![
                    id,
                    mtime_ns,
                    file_size.cast_signed(),
                    check.verdict.code(),
                    check.dr.map(f64::from),
                    check.true_peak.map(f64::from),
                    unix_secs,
                ])?;
            }
        }
        tx.commit()
    }

    pub fn clear_checks(&self) -> SqlResult<usize> {
        self.conn.execute("DELETE FROM checks", [])
    }

    pub fn clear_loudness(&self) -> SqlResult<usize> {
        self.conn.execute("DELETE FROM loudness", [])
    }

    /// Forgets what was measured of the albums of these tracks as a whole; what was
    /// measured of each track itself stays.
    pub fn forget_album_loudness(&mut self, ids: &[TrackId]) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE loudness SET m_album_gain = NULL, m_album_peak = NULL \
                 WHERE track_id = ?1",
            )?;
            for id in ids {
                stmt.execute(params![id])?;
            }
        }
        tx.commit()
    }

    /// Merges what another player knew about songs, in one transaction: the higher
    /// play count, the later last play, the earlier date added, loved songs become
    /// favourites, and a rating is taken for a song that has none here. Rows are
    /// `(track, plays, last played, added, loved, rating)`.
    pub fn merge_listening(&mut self, rows: &[ListeningRow]) -> SqlResult<()> {
        let tx = self.conn.transaction()?;
        merge_listening_in(&tx, rows)?;
        tx.commit()
    }

    /// Sets the rating of the tracks: 1 to 5 stars, 0 for none.
    pub fn set_rating(&mut self, ids: &[TrackId], rating: u8) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("UPDATE tracks SET rating = ?2 WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id, rating.min(5)])?;
            }
        }
        tx.commit()
    }

    pub fn set_favorite(&mut self, ids: &[TrackId], favorite: bool) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("UPDATE tracks SET favorite = ?2 WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id, favorite])?;
            }
        }
        tx.commit()
    }

    /// Adds a history row and bumps the play counters. Returns false if the track does
    /// not exist.
    pub fn record_play(&mut self, id: TrackId, unix_secs: i64) -> SqlResult<bool> {
        self.record_play_row(id, unix_secs).map(|row| row.is_some())
    }

    /// As [`Self::record_play`], with the history row that was added (`None`: no such
    /// track), for [`Self::set_listened_row`].
    pub fn record_play_row(&mut self, id: TrackId, unix_secs: i64) -> SqlResult<Option<i64>> {
        let tx = self.conn.transaction()?;
        let updated = tx.execute(
            "UPDATE tracks SET play_count = play_count + 1, last_played_at = ?2 WHERE id = ?1",
            params![id, unix_secs],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO history (track_id, played_at) VALUES (?1, ?2)",
            params![id, unix_secs],
        )?;
        let row = tx.last_insert_rowid();
        drop_oldest_plays(&tx, Some(row))?;
        tx.commit()?;
        Ok(Some(row))
    }

    /// How long the play of history row `row` was listened to (see
    /// [`Self::record_play_row`]). Says whether that row is there.
    pub fn set_listened_row(&self, row: i64, listened_ms: u64) -> SqlResult<bool> {
        let changed = self.conn.execute(
            "UPDATE history SET listened_ms = ?2 WHERE id = ?1",
            params![row, to_i64(listened_ms)],
        )?;
        Ok(changed > 0)
    }

    /// Adds plays that another record knew of (the app's own library data from another
    /// device) to the history, each only if it is not there yet (the same track at the
    /// same second); of one that is there, how long it was listened to is taken where
    /// that is not known here. The rows that are here stay as they are, under their
    /// ids: what was played last is told by the time of the plays
    /// ([`Self::recent_plays`]), so a play of last year that came in today does not
    /// count as the latest. The oldest plays beyond what the history keeps are
    /// dropped, as [`Self::record_play`] drops them. Returns how many plays were
    /// added.
    pub fn merge_plays(&mut self, plays: &[Play]) -> SqlResult<usize> {
        let tx = self.conn.transaction()?;
        let added = merge_plays_in(&tx, plays)?;
        tx.commit()?;
        Ok(added)
    }

    /// Takes in what another record brings (a library export of another player, the
    /// app's own library data), all of it in one transaction: the places left off, the
    /// listening rows ([`Self::merge_listening`]), the corrections, then the playlists,
    /// then the plays ([`Self::merge_plays`]). If any of it fails, none of it is in, and
    /// the same record can be taken in again as if it had never been tried. `lists` is
    /// given the playlists the database holds (`(name, tracks)`, as read inside the
    /// transaction, not as some earlier moment remembers them) and says which to make.
    pub fn take_over(
        &mut self,
        brought: Brought<'_>,
        unix_secs: i64,
        lists: impl FnOnce(Vec<(String, Vec<TrackId>)>) -> Vec<(String, Vec<TrackId>)>,
    ) -> SqlResult<TakenOver> {
        let tx = self.conn.transaction()?;
        // (Before the plays: whether a song was heard here since is told by the plays
        // that are here.)
        let places = merge_places_in(&tx, brought.places)?;
        merge_listening_in(&tx, brought.rows)?;
        let compilations = set_corrections_in(&tx, brought.corrections)?;
        let existing: Vec<(String, Vec<TrackId>)> = {
            let mut held: Vec<(i64, String, Vec<TrackId>)> = playlists_in(&tx)?
                .into_iter()
                .map(|(id, name)| (id, name, Vec::new()))
                .collect();
            let place: std::collections::HashMap<i64, usize> = held
                .iter()
                .enumerate()
                .map(|(at, (id, _, _))| (*id, at))
                .collect();
            for (playlist, _, track) in playlist_items_in(&tx)? {
                if let Some(&at) = place.get(&playlist) {
                    held[at].2.push(track);
                }
            }
            held.into_iter()
                .map(|(_, name, tracks)| (name, tracks))
                .collect()
        };
        let wanted = lists(existing);
        for (name, tracks) in &wanted {
            create_playlist_in(&tx, name, unix_secs, tracks)?;
        }
        let plays = if brought.plays.is_empty() {
            0
        } else {
            merge_plays_in(&tx, brought.plays)?
        };
        tx.commit()?;
        Ok(TakenOver {
            playlists: wanted.len(),
            plays,
            compilations,
            places,
        })
    }

    /// Every play at or after `since`, oldest first.
    pub fn plays_since(&self, since: i64) -> SqlResult<Vec<Play>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT track_id, played_at, listened_ms FROM history \
             WHERE played_at >= ?1 ORDER BY played_at, id",
        )?;
        let rows = stmt.query_map(params![since], play_of_row)?;
        rows.collect()
    }

    /// Notes how long the latest play of a track (in time) has been listened to (see
    /// `model::Play`). Returns whether there was such a play.
    pub fn set_listened(&self, id: TrackId, listened_ms: u64) -> SqlResult<bool> {
        let changed = self.conn.execute(
            "UPDATE history SET listened_ms = ?2 \
             WHERE id = (SELECT id FROM history WHERE track_id = ?1 \
                         ORDER BY played_at DESC, id DESC LIMIT 1)",
            params![id, to_i64(listened_ms)],
        )?;
        Ok(changed > 0)
    }

    /// Distinct recently played tracks, most recent first (by the time of their
    /// plays: see `merge_plays_in`).
    pub fn recent_plays(&self, limit: usize) -> SqlResult<Vec<TrackId>> {
        // The history from its latest play back, each track where it comes first:
        // of two plays of one second, the one whose row was written last is the
        // later one, whatever other rows their tracks have.
        let mut stmt = self
            .conn
            .prepare_cached("SELECT track_id FROM history ORDER BY played_at DESC, id DESC")?;
        let mut rows = stmt.query([])?;
        let mut seen = std::collections::HashSet::new();
        let mut recent: Vec<TrackId> = Vec::new();
        while recent.len() < limit {
            let Some(row) = rows.next()? else {
                break;
            };
            let track: TrackId = row.get(0)?;
            if seen.insert(track) {
                recent.push(track);
            }
        }
        Ok(recent)
    }

    // ---- playlists -----------------------------------------------------------------

    /// `(id, name)` of every playlist in creation order.
    pub fn playlists(&self) -> SqlResult<Vec<(i64, String)>> {
        playlists_in(&self.conn)
    }

    /// `(playlist id, item id, track id)` of every playlist item, grouped by playlist and
    /// ordered by position.
    pub fn all_playlist_items(&self) -> SqlResult<Vec<(i64, i64, TrackId)>> {
        playlist_items_in(&self.conn)
    }

    pub fn create_playlist(&self, name: &str, unix_secs: i64) -> SqlResult<i64> {
        self.conn.execute(
            "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
            params![name, unix_secs],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> SqlResult<bool> {
        let n = self.conn.execute(
            "UPDATE playlists SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
        Ok(n > 0)
    }

    pub fn delete_playlist(&self, id: i64) -> SqlResult<bool> {
        let n = self
            .conn
            .execute("DELETE FROM playlists WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn playlist_exists(&self, id: i64) -> SqlResult<bool> {
        self.conn
            .query_row("SELECT 1 FROM playlists WHERE id = ?1", params![id], |_| {
                Ok(())
            })
            .optional()
            .map(|found| found.is_some())
    }

    /// Appends tracks to the end of a playlist in the given order. Ids of tracks that do
    /// not exist are skipped. Returns the number of items added.
    pub fn append_playlist_items(&mut self, id: i64, tracks: &[TrackId]) -> SqlResult<usize> {
        let tx = self.conn.transaction()?;
        let added = append_items(&tx, id, tracks)?;
        tx.commit()?;
        Ok(added)
    }

    /// Creates a playlist and fills it in one transaction, so a failure cannot leave an
    /// empty playlist behind. Returns `(playlist id, items added)`.
    pub fn create_playlist_with_items(
        &mut self,
        name: &str,
        unix_secs: i64,
        tracks: &[TrackId],
    ) -> SqlResult<(i64, usize)> {
        let tx = self.conn.transaction()?;
        let made = create_playlist_in(&tx, name, unix_secs, tracks)?;
        tx.commit()?;
        Ok(made)
    }

    /// Gives the tracks that take the place of `old` (a CUE sheet's tracks, for the file
    /// they are cut from) what the user gave it, and deletes it, in one transaction: each
    /// of its places in a playlist holds them instead, in their order; if it was a
    /// favourite, they are, and its rating is theirs where they have none. Returns
    /// whether it was a favourite, and its rating.
    pub fn hand_over_track(&mut self, old: TrackId, heirs: &[TrackId]) -> SqlResult<(bool, u8)> {
        let tx = self.conn.transaction()?;
        let (favorite, rating): (bool, i64) = tx
            .query_row(
                "SELECT favorite, rating FROM tracks WHERE id = ?1",
                params![old],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((false, 0));
        let rating = rating.clamp(0, 5) as u8;
        if rating > 0 {
            let mut stmt =
                tx.prepare_cached("UPDATE tracks SET rating = ?2 WHERE id = ?1 AND rating = 0")?;
            for heir in heirs {
                stmt.execute(params![heir, rating])?;
            }
        }
        if favorite {
            let mut stmt = tx.prepare_cached("UPDATE tracks SET favorite = 1 WHERE id = ?1")?;
            for heir in heirs {
                stmt.execute(params![heir])?;
            }
        }
        let playlists: Vec<i64> = {
            let mut stmt =
                tx.prepare("SELECT DISTINCT playlist_id FROM playlist_items WHERE track_id = ?1")?;
            stmt.query_map(params![old], |r| r.get(0))?
                .collect::<SqlResult<_>>()?
        };
        for playlist in playlists {
            let items: Vec<TrackId> = {
                let mut stmt = tx.prepare(
                    "SELECT track_id FROM playlist_items WHERE playlist_id = ?1 \
                     ORDER BY position, id",
                )?;
                stmt.query_map(params![playlist], |r| r.get(0))?
                    .collect::<SqlResult<_>>()?
            };
            let handed: Vec<TrackId> = items
                .into_iter()
                .flat_map(|track| {
                    if track == old {
                        heirs.to_vec()
                    } else {
                        vec![track]
                    }
                })
                .collect();
            set_items(&tx, playlist, &handed)?;
        }
        tx.execute("DELETE FROM tracks WHERE id = ?1", params![old])?;
        tx.commit()?;
        Ok((favorite, rating))
    }

    /// Gives a playlist exactly `tracks` in one transaction: if anything fails, the
    /// playlist keeps what it had. Ids of tracks that do not exist are skipped, and a
    /// song that stays keeps its row (see `set_items`). Returns false (and changes
    /// nothing) if the playlist does not exist.
    pub fn replace_playlist_items(&mut self, id: i64, tracks: &[TrackId]) -> SqlResult<bool> {
        let tx = self.conn.transaction()?;
        let exists = tx
            .query_row("SELECT 1 FROM playlists WHERE id = ?1", params![id], |_| {
                Ok(())
            })
            .optional()?
            .is_some();
        if !exists {
            return Ok(false);
        }
        set_items(&tx, id, tracks)?;
        tx.commit()?;
        Ok(true)
    }

    pub fn remove_playlist_items(&mut self, id: i64, item_ids: &[i64]) -> SqlResult<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("DELETE FROM playlist_items WHERE id = ?1 AND playlist_id = ?2")?;
            for item in item_ids {
                stmt.execute(params![item, id])?;
            }
        }
        tx.commit()
    }

    /// Rewrites the positions of a playlist so its items follow `ordered_item_ids`.
    pub fn set_playlist_order(&mut self, id: i64, ordered_item_ids: &[i64]) -> SqlResult<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE playlist_items SET position = ?1 WHERE id = ?2 AND playlist_id = ?3",
            )?;
            for (position, item) in ordered_item_ids.iter().enumerate() {
                stmt.execute(params![to_i64(position as u64), item, id])?;
            }
        }
        tx.commit()
    }

    // ---- session state -------------------------------------------------------------

    pub fn kv_get(&self, key: &str) -> SqlResult<Option<String>> {
        self.conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()
    }

    pub fn kv_set(&self, key: &str, value: &str) -> SqlResult<()> {
        self.conn.execute(KV_UPSERT_SQL, params![key, value])?;
        Ok(())
    }

    /// Follows the folder the library lives in when it has moved.
    ///
    /// An iPhone app's container is given another path when the app is updated or
    /// restored from a backup: what was `…/Application/A/Documents/Album` is then
    /// `…/Application/B/Documents/Album`. The paths in the database are absolute, so
    /// without this every song would be a file that is gone. `home` is that folder as
    /// it is now. If it is not the one this was last called with, every path below the
    /// old one is rewritten to lie below the new one: music folders, tracks, and the
    /// record of read CUE sheets (the JSON under `sheets_key`, a list of pairs keyed by
    /// path). Paths elsewhere are left alone. All of it happens or none of it.
    ///
    /// Returns how many paths were rewritten (0 the first time and whenever the folder
    /// is where it was).
    pub fn follow_home(&mut self, home: &Path, sheets_key: &str) -> SqlResult<usize> {
        // A folder whose name is not text cannot be remembered in `kv`: left alone.
        let Some(now) = home.to_str().map(|h| h.trim_end_matches('/').to_string()) else {
            return Ok(0);
        };
        if now.is_empty() {
            return Ok(0);
        }
        let before = self.kv_get(HOME_KEY)?;
        let Some(before) = before.filter(|before| *before != now) else {
            self.kv_set(HOME_KEY, &now)?;
            return Ok(0);
        };
        let tx = self.conn.transaction()?;
        let moved = rewrite_below(&tx, &before, &now, sheets_key)?;
        tx.execute(KV_UPSERT_SQL, params![HOME_KEY, now])?;
        tx.commit()?;
        Ok(moved)
    }

    /// The tracks that name no album artist: their album is told apart by the folder
    /// they lie in, so their key is made of their path. With what the key is made of
    /// (path, album title, compilation flag) and the key they have.
    pub fn tracks_without_album_artist(&self) -> SqlResult<Vec<FolderKeyed>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, album, compilation, album_key FROM tracks \
             WHERE TRIM(album_artist) = ''",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                blob_to_path(row.get(1)?),
                row.get(2)?,
                row.get(3)?,
                row.get::<_, i64>(4)?.cast_unsigned(),
            ))
        })?;
        rows.collect()
    }

    /// The tracks of which the listener corrected the album or the album artist: the key
    /// of the album they are shown on is made of what was corrected, and is not in the
    /// database. With what it is made of.
    pub fn tracks_on_corrected_albums(&self) -> SqlResult<Vec<CorrectedAlbum>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, COALESCE(fix_album, album), \
                 COALESCE(fix_album_artist, album_artist), compilation FROM tracks \
             WHERE fix_album IS NOT NULL OR fix_album_artist IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                blob_to_path(row.get(1)?),
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect()
    }

    /// Gives tracks other album keys, all of them or none.
    pub fn set_album_keys(&mut self, keys: &[(TrackId, u64)]) -> SqlResult<()> {
        let tx = self.conn.savepoint()?;
        {
            let mut stmt = tx.prepare("UPDATE tracks SET album_key = ?2 WHERE id = ?1")?;
            for (id, key) in keys {
                stmt.execute(params![id, key.cast_signed()])?;
            }
        }
        tx.commit()
    }

    /// Follows a music folder that was moved or renamed: every path at or below
    /// `before` is rewritten to lie at or below `now`, as [`Db::follow_home`] does for
    /// the folder the library lives in. For a folder the system can still tell after it
    /// was moved (one linked on an iPhone, found again by its bookmark).
    ///
    /// Nothing happens unless `before` is a music folder of the library. A file at the
    /// new place that the library knows by itself (it was opened from there before the
    /// folder was followed) is the song that lay in the folder: that song takes over
    /// what was done with it. (Such a file is known by its resolved path: `resolved` is
    /// the new place spelled so.) If something else is known at the new place (it was
    /// added as a music folder as well) this fails and nothing is changed.
    pub fn follow_folder(
        &mut self,
        before: &Path,
        now: &Path,
        resolved: &Path,
        sheets_key: &str,
    ) -> SqlResult<Followed> {
        let text = |path: &Path| path.to_str().map(|p| p.trim_end_matches('/').to_string());
        let (Some(before), Some(now)) = (text(before), text(now)) else {
            return Ok(Followed::default());
        };
        let resolved = text(resolved).filter(|resolved| *resolved != now);
        if before.is_empty() || now.is_empty() || before == now {
            return Ok(Followed::default());
        }
        self.whole(|db| {
            let known: bool = db.conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM roots WHERE path = ?1)",
                params![before.as_bytes()],
                |row| row.get(0),
            )?;
            if !known {
                return Ok(Followed::default());
            }
            let mut merged = Vec::new();
            for now in [Some(&now), resolved.as_ref()].into_iter().flatten() {
                for (gone, keep) in db.opened_where_moved(&before, now)? {
                    db.absorb_track(keep, gone)?;
                    merged.push((gone, keep));
                }
            }
            let paths = rewrite_below(&db.conn, &before, &now, sheets_key)?;
            Ok(Followed { paths, merged })
        })
    }

    /// The songs that belong to no music folder and lie where a song at or below
    /// `before` comes to lie once that folder is at `now`: each with that song.
    fn opened_where_moved(&self, before: &str, now: &str) -> SqlResult<Vec<(TrackId, TrackId)>> {
        let opened: HashMap<Vec<u8>, TrackId> = self
            .conn
            .prepare("SELECT path, id FROM tracks WHERE root_id IS NULL")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<SqlResult<_>>()?;
        if opened.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare("SELECT path, id FROM tracks")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut found = Vec::new();
        for row in rows {
            let (path, id): (Vec<u8>, TrackId) = row?;
            if let Some(&there) = moved_path(&path, before, now).and_then(|at| opened.get(&at)) {
                found.push((there, id));
            }
        }
        Ok(found)
    }

    /// Does several things to the database as one: all that `work` does with it is
    /// kept, or (when it fails) none of it. Only what changes the database by
    /// savepoints can be a part of `work`: a transaction does not begin inside of
    /// another one.
    pub fn whole<T, E: From<rusqlite::Error>>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.conn.execute_batch("SAVEPOINT whole")?;
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self)));
        let done = match done {
            Ok(Ok(value)) => match self.conn.execute_batch("RELEASE whole") {
                Ok(()) => return Ok(value),
                Err(error) => Ok(Err(error.into())),
            },
            other => other,
        };
        // (Where the failure ended the transaction by itself, as a full disk does,
        // there is nothing to take back.)
        if let Err(error) = self.conn.execute_batch("ROLLBACK TO whole; RELEASE whole") {
            tracing::debug!(%error, "nothing was left to take back in the database");
        }
        match done {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Saves the playback session in one transaction: the play queue when `queue` is
    /// given (it replaces the saved one; entries whose track does not exist are
    /// skipped), and the rest of the session as `value` under `key`. Both are written or
    /// neither is, so the saved current item always belongs to the saved queue.
    /// A negative track id names a track of a media server (`remote_tracks`); its
    /// entry goes to `remote_queue` under the same position.
    pub fn save_session(
        &mut self,
        queue: Option<&[(u64, TrackId)]>,
        values: &[(&str, &str)],
    ) -> SqlResult<()> {
        let tx = self.conn.transaction()?;
        if let Some(items) = queue {
            tx.execute("DELETE FROM queue", [])?;
            tx.execute("DELETE FROM remote_queue", [])?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO queue (position, item_id, track_id) \
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?3)",
            )?;
            let mut remote = tx.prepare_cached(
                "INSERT INTO remote_queue (position, item_id, remote_id) \
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM remote_tracks WHERE id = ?3)",
            )?;
            for (position, (item_id, track_id)) in items.iter().enumerate() {
                let position = to_i64(position as u64);
                if *track_id < 0 {
                    remote.execute(params![position, item_id.cast_signed(), -track_id])?;
                } else {
                    stmt.execute(params![position, item_id.cast_signed(), track_id])?;
                }
            }
        }
        for (key, value) in values {
            tx.execute(KV_UPSERT_SQL, params![key, value])?;
        }
        tx.commit()
    }

    /// Where the user left off in a track, if that was remembered.
    pub fn resume_point(&self, track: TrackId) -> SqlResult<Option<u64>> {
        self.conn
            .query_row(
                "SELECT position_ms FROM resume_points WHERE track_id = ?1",
                params![track],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map(|ms| ms.map(|ms| ms.max(0).cast_unsigned()))
    }

    /// Every remembered place, by track.
    pub fn resume_points(&self) -> SqlResult<Vec<(TrackId, u64)>> {
        let dated = self.resume_points_dated()?;
        Ok(dated
            .into_iter()
            .map(|(track, (position_ms, _))| (track, position_ms))
            .collect())
    }

    /// Every remembered place with the moment it was saved (Unix seconds), by track:
    /// `(position, saved at)`. Where two rows become one, the place that was saved
    /// later is kept (see `hand_resume_point`), and who keeps the places beside the
    /// database has to tell the same.
    pub fn resume_points_dated(&self) -> SqlResult<Vec<(TrackId, (u64, i64))>> {
        let mut stmt = self
            .conn
            .prepare("SELECT track_id, position_ms, saved_at FROM resume_points")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, TrackId>(0)?,
                (
                    r.get::<_, i64>(1)?.max(0).cast_unsigned(),
                    r.get::<_, i64>(2)?,
                ),
            ))
        })?;
        rows.collect()
    }

    /// Remembers where the user left off in a track, or forgets it (`None`).
    pub fn set_resume_point(
        &self,
        track: TrackId,
        position_ms: Option<u64>,
        unix_secs: i64,
    ) -> SqlResult<()> {
        match position_ms {
            Some(ms) => self.conn.execute(
                "INSERT INTO resume_points (track_id, position_ms, saved_at) \
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1) \
                 ON CONFLICT(track_id) DO UPDATE SET position_ms = excluded.position_ms, \
                 saved_at = excluded.saved_at",
                params![track, to_i64(ms), unix_secs],
            )?,
            None => self.conn.execute(
                "DELETE FROM resume_points WHERE track_id = ?1",
                params![track],
            )?,
        };
        Ok(())
    }

    pub fn load_queue(&self) -> SqlResult<Vec<(u64, TrackId)>> {
        let mut stmt = self.conn.prepare(
            "SELECT item_id, track_id FROM ( \
                 SELECT position, item_id, track_id FROM queue \
                 UNION ALL \
                 SELECT position, item_id, -remote_id FROM remote_queue \
             ) ORDER BY position",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?.cast_unsigned(), r.get(1)?)))?;
        rows.collect()
    }

    /// The tracks of media servers that are kept.
    pub fn remote_tracks(&self) -> SqlResult<Vec<RemoteRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, url, server, title, artist, album_artist, album, track_no, genre, \
                    duration_ms, container, sample_rate, channels, bit_depth, file_size, \
                    art_url, art_id, added_at \
             FROM remote_tracks",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RemoteRow {
                id: r.get(0)?,
                url: r.get(1)?,
                server: r.get(2)?,
                title: r.get(3)?,
                artist: r.get(4)?,
                album_artist: r.get(5)?,
                album: r.get(6)?,
                track_no: r.get(7)?,
                genre: r.get(8)?,
                duration_ms: r.get::<_, i64>(9)?.max(0).cast_unsigned(),
                container: r.get(10)?,
                sample_rate: r.get(11)?,
                channels: r.get(12)?,
                bit_depth: r.get(13)?,
                file_size: r.get::<_, i64>(14)?.max(0).cast_unsigned(),
                art_url: r.get(15)?,
                art_id: r.get(16)?,
                added_at: r.get(17)?,
            })
        })?;
        rows.collect()
    }

    /// Keeps a track of a media server, or brings what is kept of it (by its address)
    /// up to date, and returns its row. `row.id` and `row.art_id` are not used: a
    /// cover that was fetched stays for as long as the cover's address is the same.
    pub fn upsert_remote_track(&self, row: &RemoteRow) -> SqlResult<i64> {
        self.conn.query_row(
            "INSERT INTO remote_tracks (url, server, title, artist, album_artist, album, \
                 track_no, genre, duration_ms, container, sample_rate, channels, bit_depth, \
                 file_size, art_url, added_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
             ON CONFLICT(url) DO UPDATE SET \
                 server = excluded.server, title = excluded.title, artist = excluded.artist, \
                 album_artist = excluded.album_artist, album = excluded.album, \
                 track_no = excluded.track_no, genre = excluded.genre, \
                 duration_ms = excluded.duration_ms, container = excluded.container, \
                 sample_rate = excluded.sample_rate, channels = excluded.channels, \
                 bit_depth = excluded.bit_depth, file_size = excluded.file_size, \
                 art_id = CASE WHEN remote_tracks.art_url IS excluded.art_url \
                               THEN remote_tracks.art_id END, \
                 art_url = excluded.art_url \
             RETURNING id",
            params![
                row.url,
                row.server,
                row.title,
                row.artist,
                row.album_artist,
                row.album,
                row.track_no,
                row.genre,
                to_i64(row.duration_ms),
                row.container,
                row.sample_rate,
                row.channels,
                row.bit_depth,
                to_i64(row.file_size),
                row.art_url,
                row.added_at,
            ],
            |r| r.get(0),
        )
    }

    /// A transaction for writes that are made one by one through this handle
    /// (`upsert_remote_track`): they reach the disk together when it is committed,
    /// and none of them does when it is dropped without.
    pub fn batch(&self) -> SqlResult<rusqlite::Transaction<'_>> {
        self.conn.unchecked_transaction()
    }

    /// The cover that was fetched for a server's track (its id in the cover cache).
    pub fn set_remote_art(&self, id: i64, art_id: Option<&str>) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE remote_tracks SET art_id = ?2 WHERE id = ?1",
            params![id, art_id],
        )?;
        Ok(())
    }

    /// Forgets the servers' tracks that the saved queue does not name: they are kept
    /// for the queue only. Returns how many went.
    pub fn prune_remote_tracks(&self) -> SqlResult<usize> {
        self.conn.execute(
            "DELETE FROM remote_tracks WHERE id NOT IN (SELECT remote_id FROM remote_queue)",
            [],
        )
    }
}

/// Every playlist as `(id, name)`, in the order they were made.
fn playlists_in(conn: &Connection) -> SqlResult<Vec<(i64, String)>> {
    let mut stmt = conn.prepare("SELECT id, name FROM playlists ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// `(playlist id, item id, track id)` of every playlist item (see
/// `Db::all_playlist_items`).
fn playlist_items_in(conn: &Connection) -> SqlResult<Vec<(i64, i64, TrackId)>> {
    let mut stmt = conn.prepare(
        "SELECT playlist_id, id, track_id FROM playlist_items \
         ORDER BY playlist_id, position, id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    rows.collect()
}

/// Makes a playlist and fills it (see `Db::create_playlist_with_items`). Returns
/// `(playlist id, items added)`.
fn create_playlist_in(
    tx: &rusqlite::Transaction<'_>,
    name: &str,
    unix_secs: i64,
    tracks: &[TrackId],
) -> SqlResult<(i64, usize)> {
    tx.execute(
        "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
        params![name, unix_secs],
    )?;
    let id = tx.last_insert_rowid();
    let added = append_items(tx, id, tracks)?;
    Ok((id, added))
}

/// See `Db::merge_listening`.
fn merge_listening_in(tx: &rusqlite::Transaction<'_>, rows: &[ListeningRow]) -> SqlResult<()> {
    let mut stmt = tx.prepare_cached(
        "UPDATE tracks SET \
             play_count = MAX(play_count, ?2), \
             last_played_at = CASE WHEN ?3 IS NULL THEN last_played_at \
                 WHEN last_played_at IS NULL OR ?3 > last_played_at THEN ?3 \
                 ELSE last_played_at END, \
             added_at = CASE WHEN ?4 IS NOT NULL AND ?4 < added_at THEN ?4 ELSE added_at END, \
             favorite = favorite OR ?5, \
             rating = CASE WHEN rating = 0 THEN ?6 ELSE rating END \
             WHERE id = ?1",
    )?;
    for (id, plays, last, added, loved, rating) in rows {
        stmt.execute(params![id, plays, last, added, loved, rating.min(&5)])?;
    }
    Ok(())
}

/// Takes in places left off elsewhere: of two in one song the one saved later stays;
/// one from before the song was last played here, where no place is remembered any
/// more, is not brought back (the song was heard to its end since). Returns those that
/// were taken.
fn merge_places_in(
    tx: &rusqlite::Transaction<'_>,
    places: &[PlaceRow],
) -> SqlResult<Vec<PlaceRow>> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO resume_points (track_id, position_ms, saved_at) \
         SELECT id, ?2, ?3 FROM tracks WHERE id = ?1 AND ( \
             last_played_at IS NULL OR last_played_at <= ?3 \
             OR EXISTS (SELECT 1 FROM resume_points WHERE track_id = ?1)) \
         ON CONFLICT(track_id) DO UPDATE SET position_ms = excluded.position_ms, \
         saved_at = excluded.saved_at WHERE excluded.saved_at > saved_at",
    )?;
    let mut taken = Vec::new();
    for &(id, position_ms, saved_at) in places {
        if stmt.execute(params![id, to_i64(position_ms), saved_at])? > 0 {
            taken.push((id, position_ms, saved_at));
        }
    }
    Ok(taken)
}

/// A row of the history as a play: `track_id, played_at, listened_ms`.
fn play_of_row(row: &Row<'_>) -> SqlResult<Play> {
    Ok((row.get(0)?, row.get(1)?, known_listened(row.get(2)?)))
}

/// The time listened a history row holds, where it is one a play can have (not
/// negative, not beyond [`MAX_LISTENED_MS`]): any other is not known.
fn known_listened(stored: Option<i64>) -> Option<u64> {
    stored
        .and_then(|ms| u64::try_from(ms).ok())
        .filter(|ms| *ms <= MAX_LISTENED_MS)
}

/// Drops the oldest plays beyond what the history keeps. The history is read in the
/// order of time (see [`merge_plays_in`]), so the oldest are the oldest in time,
/// whenever their rows were written.
///
/// `counted` is the row of a play that was counted just now. It stays whatever its
/// time says, and the oldest of the others go: with a clock that is behind the plays
/// that are kept (set back, or ahead when they were counted) the play that is going
/// on would be the oldest, and go at once with the row its time listened is written
/// to.
fn drop_oldest_plays(conn: &Connection, counted: Option<i64>) -> SqlResult<()> {
    let rows: i64 = conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))?;
    if rows > HISTORY_KEEP_ROWS {
        // (`IS NOT` of no row at all holds for every row.)
        conn.execute(
            "DELETE FROM history WHERE id IN ( \
                 SELECT id FROM history WHERE id IS NOT ?2 \
                 ORDER BY played_at DESC, id DESC LIMIT -1 OFFSET ?1)",
            params![HISTORY_KEEP_ROWS - i64::from(counted.is_some()), counted],
        )?;
    }
    Ok(())
}

/// See `Db::merge_plays`.
///
/// The rows that are here are not written anew to put those that come in between
/// them: a row is known by its id outside the database (the play that is going on,
/// whose time listened is still being written; the plays a link made by hand is taken
/// back with), and written anew it would be another row. That is why the history is
/// read in the order of time (`played_at`, and of the plays of one second the order
/// their rows were written in), not in that of its rows alone.
fn merge_plays_in(tx: &rusqlite::Transaction<'_>, plays: &[Play]) -> SqlResult<usize> {
    // The plays that are here: the row of each, and whether its time listened is known.
    let mut known: std::collections::HashMap<(TrackId, i64), (i64, bool)> = {
        let mut stmt =
            tx.prepare("SELECT id, track_id, played_at, listened_ms FROM history ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                (row.get(1)?, row.get(2)?),
                (row.get(0)?, known_listened(row.get(3)?).is_some()),
            ))
        })?;
        rows.collect::<SqlResult<_>>()?
    };
    // (A song that was taken out of the library since the plays were matched has no
    // plays any more: a scan may run beside this.)
    let mut add = tx.prepare(
        "INSERT INTO history (track_id, played_at, listened_ms) \
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1)",
    )?;
    let mut fill = tx.prepare("UPDATE history SET listened_ms = ?2 WHERE id = ?1")?;
    let mut added = 0usize;
    for &(track, when, listened) in plays {
        // (A time no play lasts is not known, whoever says it.)
        let listened = listened.filter(|ms| *ms <= MAX_LISTENED_MS);
        match known.get_mut(&(track, when)) {
            Some((row, timed)) => {
                if let (false, Some(ms)) = (*timed, listened) {
                    fill.execute(params![*row, to_i64(ms)])?;
                    *timed = true;
                }
            }
            None => {
                if add.execute(params![track, when, listened.map(to_i64)])? > 0 {
                    known.insert((track, when), (tx.last_insert_rowid(), listened.is_some()));
                    added += 1;
                }
            }
        }
    }
    if added > 0 {
        drop_oldest_plays(tx, None)?;
    }
    Ok(added)
}

/// Gives a playlist exactly `tracks`, in that order (ids of tracks that do not exist
/// are skipped), leaving in their rows the songs that stay: each time a track comes
/// it keeps the next of the rows it has in the list, in the order of their places,
/// a row is added where it has no more, and the rows that are left over go.
///
/// Not "delete all, add all": a row is known by its id outside the database (what is
/// selected in the window, the places a link made by hand is taken back with), and
/// added anew it would be another row.
fn set_items(tx: &rusqlite::Transaction<'_>, id: i64, tracks: &[TrackId]) -> SqlResult<()> {
    let mut rows_of: std::collections::HashMap<TrackId, std::collections::VecDeque<i64>> =
        std::collections::HashMap::new();
    {
        let mut stmt = tx.prepare_cached(
            "SELECT id, track_id FROM playlist_items WHERE playlist_id = ?1 \
             ORDER BY position, id",
        )?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))?;
        for row in rows {
            let (item, track): (i64, TrackId) = row?;
            rows_of.entry(track).or_default().push_back(item);
        }
    }
    let mut place = tx.prepare_cached("UPDATE playlist_items SET position = ?1 WHERE id = ?2")?;
    let mut add = tx.prepare_cached(
        "INSERT INTO playlist_items (playlist_id, track_id, position) \
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?2)",
    )?;
    let mut position: i64 = 0;
    for track in tracks {
        let kept = rows_of.get_mut(track).and_then(|rows| rows.pop_front());
        let there = match kept {
            Some(item) => place.execute(params![position, item])? > 0,
            None => add.execute(params![id, track, position])? > 0,
        };
        if there {
            position += 1;
        }
    }
    let mut leave = tx.prepare_cached("DELETE FROM playlist_items WHERE id = ?1")?;
    for item in rows_of.values().flatten() {
        leave.execute(params![item])?;
    }
    Ok(())
}

fn append_items(tx: &rusqlite::Transaction<'_>, id: i64, tracks: &[TrackId]) -> SqlResult<usize> {
    let mut position: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_items WHERE playlist_id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let mut added = 0;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO playlist_items (playlist_id, track_id, position) \
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?2)",
    )?;
    for track in tracks {
        if stmt.execute(params![id, track, position])? > 0 {
            position += 1;
            added += 1;
        }
    }
    Ok(added)
}

/// Opens a connection, verifies the file and applies the connection settings.
fn open_checked(path: &Path) -> SqlResult<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let mut check = quick_check(&conn)?;
    if !check.eq_ignore_ascii_case("ok") {
        // Only the indexes may be wrong (they are made from the tables): made anew,
        // the library is whole. Otherwise the file is damaged (moved aside).
        tracing::warn!(%check, "the library database failed its check; rebuilding its indexes");
        if conn.execute_batch("REINDEX").is_ok() {
            check = quick_check(&conn)?;
        }
    }
    if !check.eq_ignore_ascii_case("ok") {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(check),
        ));
    }
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // On Apple's systems a file that is "synced" may still sit in the drive's own
    // cache; only the full sync puts it on the disk. A power cut while the log is
    // written back into the database (a checkpoint) could otherwise leave the file
    // damaged, and a damaged database is replaced by an empty one. Costs at
    // checkpoints only; elsewhere it changes nothing.
    conn.pragma_update(None, "checkpoint_fullfsync", true)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// What SQLite says of the whole of a database: "ok", or what is wrong with it.
pub(super) fn quick_check(conn: &Connection) -> SqlResult<String> {
    conn.query_row("PRAGMA quick_check", [], |r| r.get(0))
}

/// True for SQLITE_CORRUPT and SQLITE_NOTADB (and a failed `quick_check`, which
/// `open_checked` reports as SQLITE_CORRUPT).
fn is_corruption(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if e.code == ErrorCode::DatabaseCorrupt || e.code == ErrorCode::NotADatabase
    )
}

fn has_user_tables(conn: &Connection) -> SqlResult<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

/// Runs one migration step inside the upgrade's transaction (see [`Db::open`]).
fn apply_migration(conn: &Connection, sql: &str, target_version: u32) -> SqlResult<()> {
    conn.execute_batch(sql)?;
    conn.pragma_update(None, "user_version", target_version)
}

/// How often [`backup_and_lock`] tries again when another connection commits between
/// the copy and the lock.
const BACKUP_ATTEMPTS: usize = 5;

/// Copies the database to `<path>.bak-v<version>` and leaves `conn` inside a
/// `BEGIN IMMEDIATE` transaction (holding the write lock), with nothing committed by
/// anyone between the copy and the lock: the copy is exactly the state the upgrade
/// starts from.
///
/// The copy is made with `VACUUM INTO`, which reads one consistent snapshot of the
/// database, write-ahead log included, while other connections go on using it. (Copying
/// the file itself is only complete after a checkpoint, which a reader can keep from
/// finishing.) It is written under a temporary name and renamed when complete, so a
/// backup file is never a partial one.
fn backup_and_lock(conn: &Connection, path: &Path, version: u32) -> Result<PathBuf, DbError> {
    let backup = sibling(path, &format!(".bak-v{version}"));
    let partial = sibling(path, &format!(".bak-v{version}.partial"));
    let partial_name = partial.to_str().ok_or_else(|| {
        DbError::Io(io::Error::new(
            io::ErrorKind::InvalidFilename,
            "the database folder's path cannot be passed to SQLite",
        ))
    })?;
    for attempt in 1..=BACKUP_ATTEMPTS {
        // `VACUUM INTO` refuses a target that exists (a leftover of an interrupted run).
        match fs::remove_file(&partial) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let before: i64 = conn.pragma_query_value(None, "data_version", |r| r.get(0))?;
        conn.execute("VACUUM INTO ?1", params![partial_name])?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        // Changes only when another connection committed since `before`.
        let after: i64 = conn.pragma_query_value(None, "data_version", |r| r.get(0))?;
        if after == before {
            // Opened for writing: Windows only flushes a file through a handle that
            // may write to it (a read-only handle fails with "access denied").
            let finished = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&partial)
                .and_then(|f| f.sync_all())
                .and_then(|()| fs::rename(&partial, &backup));
            if let Err(e) = finished {
                let _ = conn.execute_batch("ROLLBACK");
                let _ = fs::remove_file(&partial);
                return Err(e.into());
            }
            return Ok(backup);
        }
        conn.execute_batch("ROLLBACK")?;
        tracing::debug!(attempt, "the database changed while it was being backed up");
    }
    let _ = fs::remove_file(&partial);
    Err(DbError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some("the database kept changing while it was being backed up".into()),
    )))
}

/// Renames an unusable database (and its WAL/SHM companions) out of the way.
fn move_aside(path: &Path) -> io::Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut target = sibling(path, &format!(".corrupt-{stamp}"));
    let mut attempt = 1;
    while target.exists() {
        target = sibling(path, &format!(".corrupt-{stamp}-{attempt}"));
        attempt += 1;
    }
    fs::rename(path, &target)?;
    for suffix in ["-wal", "-shm"] {
        let companion = sibling(path, suffix);
        if companion.exists() {
            let _ = fs::rename(&companion, sibling(&target, suffix));
        }
    }
    Ok(target)
}

/// `path` with `suffix` appended to its file name.
/// The copies made before upgrades (`<name>.bak-v<N>`) are kept one deep: that of the
/// last upgrade stays, those before it go. Each is a whole copy of the library, and
/// nothing else ever removes them.
fn prune_backups(path: &Path) {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{name}.bak-v");
    let mut backups: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().into_string().ok()?;
            let version = file.strip_prefix(&prefix)?.parse().ok()?;
            Some((version, entry.path()))
        })
        .collect();
    backups.sort_by_key(|(version, _)| *version);
    backups.pop();
    for (version, old) in backups {
        match fs::remove_file(&old) {
            Ok(()) => tracing::info!(version, "an older copy of the library database was removed"),
            Err(error) => tracing::debug!(version, %error, "an older copy of the database stays"),
        }
    }
}

pub(super) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// `path`, which lies at or below the folder `before`, as it is with that folder at
/// `now`; `None` for a path elsewhere.
fn moved_path(path: &[u8], before: &str, now: &str) -> Option<Vec<u8>> {
    // What follows `before` in it (nothing, for the folder itself).
    let rest = path.strip_prefix(before.as_bytes())?;
    (rest.is_empty() || rest[0] == b'/').then(|| [now.as_bytes(), rest].concat())
}

/// Rewrites every path at or below the folder `before` to lie at or below `now`: music
/// folders, tracks, the files remembered as removed from the library, and the record
/// of read CUE sheets (the JSON under `sheets_key`, a list of pairs keyed by path).
/// Returns how many paths were rewritten.
fn rewrite_below(tx: &Connection, before: &str, now: &str, sheets_key: &str) -> SqlResult<usize> {
    let below = |path: &[u8]| moved_path(path, before, now);
    let mut moved = 0;
    for table in ["roots", "tracks"] {
        let rows: Vec<(i64, Vec<u8>)> = tx
            .prepare(&format!("SELECT id, path FROM {table}"))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<SqlResult<_>>()?;
        let mut update = tx.prepare(&format!("UPDATE {table} SET path = ?2 WHERE id = ?1"))?;
        for (id, path) in rows {
            if let Some(path) = below(&path) {
                update.execute(params![id, path])?;
                moved += 1;
            }
        }
    }
    // What was removed from the library is known by its path as well: left behind, a
    // removed song would be back after the move (on an iPhone: after every update of
    // the app), and the list would name files that are nowhere.
    let removed: Vec<Vec<u8>> = tx
        .prepare("SELECT path FROM removed_files")?
        .query_map([], |row| row.get(0))?
        .collect::<SqlResult<_>>()?;
    {
        let mut update =
            tx.prepare("UPDATE OR REPLACE removed_files SET path = ?2 WHERE path = ?1")?;
        for path in removed {
            if let Some(moved_to) = below(&path) {
                update.execute(params![path, moved_to])?;
                moved += 1;
            }
        }
    }
    let sheets: Option<String> = tx
        .query_row(
            "SELECT value FROM kv WHERE key = ?1",
            params![sheets_key],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(mut records) =
        sheets.and_then(|json| serde_json::from_str::<Vec<(String, serde_json::Value)>>(&json).ok())
    {
        for (key, _) in &mut records {
            if let Some(path) = below(key.as_bytes()).and_then(|p| String::from_utf8(p).ok()) {
                *key = path;
                moved += 1;
            }
        }
        if let Ok(json) = serde_json::to_string(&records) {
            tx.execute(KV_UPSERT_SQL, params![sheets_key, json])?;
        }
    }
    Ok(moved)
}

/// The `kv` key of the folder the library moves with (see [`Db::follow_home`]).
const HOME_KEY: &str = "home";

fn path_to_blob(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    crate::platform::path_to_bytes(path)
}

fn blob_to_path(blob: Vec<u8>) -> PathBuf {
    crate::platform::path_from_bytes(blob)
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn clamp_u8(value: i64) -> u8 {
    u8::try_from(value.max(0)).unwrap_or(u8::MAX)
}

/// Lets go of what the listener corrected of a song (`?1`) where its file says the
/// same now (see `model::Correction`). (Each value is of the row as it was.)
static SETTLE_CORRECTIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    let texts = FIX_TEXTS
        .iter()
        .map(|(fix, tag)| format!("{fix} = CASE WHEN {fix} = {tag} THEN NULL ELSE {fix} END"));
    let numbers = FIX_NUMBERS.iter().map(|(fix, set, tag)| {
        format!(
            "{fix} = CASE WHEN {set} = 1 AND {fix} IS {tag} THEN NULL ELSE {fix} END, \
             {set} = CASE WHEN {set} = 1 AND {fix} IS {tag} THEN 0 ELSE {set} END"
        )
    });
    format!(
        "UPDATE tracks SET {} WHERE id = ?1 AND NOT ({})",
        texts.chain(numbers).collect::<Vec<_>>().join(", "),
        *NOTHING_FIXED
    )
});

static WRITE_CORRECTION_SQL: LazyLock<String> = LazyLock::new(|| {
    let count = FIX_TEXTS.len() + 2 * FIX_NUMBERS.len();
    let values: Vec<String> = (2..2 + count).map(|i| format!("?{i}")).collect();
    format!(
        "UPDATE tracks SET ({}) = ({}) WHERE id = ?1",
        *FIX_COLS,
        values.join(", ")
    )
});

/// Writes what the listener corrected of the song `id` (all of it: an empty
/// correction clears it).
fn write_correction(conn: &Connection, id: TrackId, correction: &Correction) -> SqlResult<()> {
    conn.execute(
        &WRITE_CORRECTION_SQL,
        params![
            id,
            correction.title,
            correction.artist,
            correction.album,
            correction.album_artist,
            correction.genre,
            correction.year.flatten(),
            correction.year.is_some(),
            correction.disc.flatten(),
            correction.disc.is_some(),
            correction.track.flatten(),
            correction.track.is_some(),
        ],
    )?;
    Ok(())
}

/// See [`Db::set_corrections`].
fn set_corrections_in(
    tx: &rusqlite::Transaction<'_>,
    corrections: &[(TrackId, Correction)],
) -> SqlResult<Vec<Option<bool>>> {
    let mut flags = Vec::with_capacity(corrections.len());
    for (id, correction) in corrections {
        let flag: Option<bool> = tx
            .query_row(
                "SELECT compilation FROM tracks WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if flag.is_some() {
            write_correction(tx, *id, correction)?;
            tx.execute(&SETTLE_CORRECTIONS_SQL, params![id])?;
        }
        flags.push(flag);
    }
    Ok(flags)
}

/// What is corrected of a song, from the columns [`FIX_COLS`] names, the first of them
/// at `at`.
fn correction_at(row: &Row<'_>, at: usize) -> SqlResult<Correction> {
    // A number that is corrected: `Some(None)` where it is corrected to none.
    let number = |at: usize| -> SqlResult<Option<Option<i64>>> {
        let set: bool = row.get(at + 1)?;
        set.then(|| row.get(at)).transpose()
    };
    let numbers = at + FIX_TEXTS.len();
    Ok(Correction {
        title: row.get(at)?,
        artist: row.get(at + 1)?,
        album: row.get(at + 2)?,
        album_artist: row.get(at + 3)?,
        genre: row.get(at + 4)?,
        year: number(numbers)?.map(|year| year.map(clamp_i32)),
        disc: number(numbers + 2)?.map(|disc| disc.map(clamp_u32)),
        track: number(numbers + 4)?.map(|track| track.map(clamp_u32)),
    })
}

/// `Track::credits` as they are kept: `NULL` for none.
fn credits_to_text(track: &Track) -> Option<String> {
    let credits = track.credits.as_deref()?;
    serde_json::to_string(credits).ok()
}

/// The credits a row holds. A text that cannot be read is none: they come from the
/// file, and are made again when it is read the next time.
fn credits_of(text: Option<String>) -> Option<Arc<Credits>> {
    serde_json::from_str::<Credits>(&text?).ok()?.kept()
}

/// Where the way the prints were made is kept (see [`Db::keep_prints_of`]).
const PRINT_VERSION_KEY: &str = "print_version";

/// The track `id` as `conn` sees it (in a transaction that is not committed yet, say).
fn track_on(conn: &Connection, id: TrackId) -> SqlResult<Option<StoredTrack>> {
    let sql = format!("{} WHERE id = ?1", *SELECT_TRACKS_SQL);
    conn.query_row(&sql, params![id], row_to_track).optional()
}

/// Whether a database error may not come again if what failed is done once more: the
/// database was busy or locked, or short of room or memory, or a read or a write
/// failed. Not so a constraint that was not met, which comes again every time.
pub fn is_transient(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(
            ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::DiskFull
                | ErrorCode::SystemIoFailure
                | ErrorCode::OutOfMemory
        )
    )
}

fn row_to_track(row: &Row<'_>) -> SqlResult<StoredTrack> {
    let gain = |index: usize| -> SqlResult<Option<f32>> {
        Ok(row.get::<_, Option<f64>>(index)?.map(|v| v as f32))
    };
    Ok(StoredTrack {
        track: Track {
            id: row.get(0)?,
            path: blob_to_path(row.get(1)?),
            root_id: row.get(2)?,
            available: row.get(3)?,
            title: row.get(4)?,
            artist: row.get(5)?,
            album_artist: row.get(6)?,
            album: row.get(7)?,
            album_key: row.get::<_, i64>(8)?.cast_unsigned(),
            disc_no: row.get::<_, Option<i64>>(10)?.map(clamp_u32),
            track_no: row.get::<_, Option<i64>>(11)?.map(clamp_u32),
            year: row.get::<_, Option<i64>>(12)?.map(clamp_i32),
            genre: row.get(13)?,
            credits: credits_of(row.get(29)?),
            duration_ms: row.get::<_, i64>(14)?.max(0).cast_unsigned(),
            codec: row.get(15)?,
            container: row.get(16)?,
            sample_rate: clamp_u32(row.get(17)?),
            channels: clamp_u8(row.get(18)?),
            bit_depth: row.get::<_, Option<i64>>(19)?.map(clamp_u8),
            bitrate_kbps: row.get::<_, Option<i64>>(20)?.map(clamp_u32),
            file_size: row.get::<_, i64>(21)?.max(0).cast_unsigned(),
            mtime_ns: row.get(22)?,
            replaygain: ReplayGainTags {
                track_gain_db: gain(23)?,
                track_peak: gain(24)?,
                album_gain_db: gain(25)?,
                album_peak: gain(26)?,
            },
            measured: gain(34)?
                .map(|track_gain| -> SqlResult<ReplayGainTags> {
                    Ok(ReplayGainTags {
                        track_gain_db: Some(track_gain),
                        track_peak: gain(35)?,
                        album_gain_db: gain(36)?,
                        album_peak: gain(37)?,
                    })
                })
                .transpose()?,
            unmeasurable: false,
            check: row
                .get::<_, Option<i64>>(38)?
                .and_then(CheckVerdict::from_code)
                .map(|verdict| -> SqlResult<FileCheck> {
                    Ok(FileCheck {
                        verdict,
                        dr: gain(39)?,
                        true_peak: gain(40)?,
                    })
                })
                .transpose()?,
            art_id: row.get(27)?,
            favorite: row.get(30)?,
            rating: row.get::<_, i64>(41)?.clamp(0, 5) as u8,
            play_count: clamp_u32(row.get(31)?),
            last_played_at: row.get(32)?,
            added_at: row.get(33)?,
        },
        compilation: row.get(9)?,
        art_from_folder: row.get(28)?,
        correction: Some(correction_at(row, 42)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(path: &str, root_id: Option<i64>) -> StoredTrack {
        StoredTrack {
            track: Track {
                id: 0,
                path: PathBuf::from(path),
                root_id,
                available: true,
                title: "밤편지".into(),
                artist: "아이유".into(),
                album_artist: "아이유".into(),
                album: "Palette 🎨".into(),
                album_key: 0xfedc_ba98_7654_3210,
                disc_no: Some(1),
                track_no: Some(4),
                year: Some(2017),
                genre: "K-Pop".into(),
                credits: None,
                duration_ms: 253_000,
                codec: "FLAC".into(),
                container: "FLAC".into(),
                sample_rate: 44_100,
                channels: 2,
                bit_depth: Some(16),
                bitrate_kbps: Some(912),
                file_size: 28_000_000,
                mtime_ns: 1_700_000_000_123_456_789,
                replaygain: ReplayGainTags {
                    track_gain_db: Some(-6.54),
                    track_peak: Some(0.98),
                    album_gain_db: None,
                    album_peak: None,
                },
                measured: None,
                unmeasurable: false,
                check: None,
                art_id: Some("0123456789abcdef".into()),
                favorite: false,
                rating: 0,
                play_count: 0,
                last_played_at: None,
                added_at: 1_700_000_000,
            },
            compilation: true,
            art_from_folder: false,
            correction: None,
        }
    }

    /// The place the listener left off in a long track goes with what else was done
    /// with it when its row is taken into another (the file was copied elsewhere and
    /// the old one removed, or linked by hand), the later of two places stays, and a
    /// link taken back gives each row the place it had.
    #[test]
    fn the_place_left_off_goes_with_a_row_taken_into_another() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/music/new/book.m4b", None),
                sample_track("/music/old/book.m4b", None),
                sample_track("/music/new/mix.flac", None),
                sample_track("/music/old/mix.flac", None),
                sample_track("/music/new/talk.flac", None),
                sample_track("/music/old/talk.flac", None),
            ])
            .unwrap();
        // Only the old row has a place.
        db.set_resume_point(ids[1], Some(2_400_000), 100).unwrap();
        db.absorb_track(ids[0], ids[1]).unwrap().unwrap();
        assert_eq!(db.resume_point(ids[0]).unwrap(), Some(2_400_000));
        // Both have one: the later one stays, whichever row it was in.
        db.set_resume_point(ids[2], Some(60_000), 200).unwrap();
        db.set_resume_point(ids[3], Some(90_000), 100).unwrap();
        db.absorb_track(ids[2], ids[3]).unwrap().unwrap();
        assert_eq!(db.resume_point(ids[2]).unwrap(), Some(60_000));
        db.set_resume_point(ids[5], Some(90_000), 300).unwrap();
        db.set_resume_point(ids[4], Some(60_000), 200).unwrap();
        // (The other way of putting two rows together: the old row stays.)
        db.relink_track(ids[5], ids[4]).unwrap().unwrap();
        assert_eq!(db.resume_point(ids[5]).unwrap(), Some(90_000));
        assert_eq!(db.resume_points().unwrap().len(), 3);

        // A link made by hand and taken back: each row has its place again.
        let more = db
            .upsert_tracks(&[
                sample_track("/music/new/opera.flac", None),
                sample_track("/music/old/opera.flac", None),
            ])
            .unwrap();
        let (keep, gone) = (more[0], more[1]);
        db.set_resume_point(gone, Some(3_000_000), 400).unwrap();
        let (_, undo) = db.absorb_track_undoable(keep, gone).unwrap().unwrap();
        assert_eq!(db.resume_point(keep).unwrap(), Some(3_000_000));
        db.undo_absorb(&undo).unwrap().unwrap();
        assert_eq!(db.resume_point(gone).unwrap(), Some(3_000_000));
        assert_eq!(db.resume_point(keep).unwrap(), None);
        // Left off anew in the row that stays, after the link: that stays there.
        let (_, undo) = db.absorb_track_undoable(keep, gone).unwrap().unwrap();
        db.set_resume_point(keep, Some(3_100_000), 500).unwrap();
        db.undo_absorb(&undo).unwrap().unwrap();
        assert_eq!(db.resume_point(gone).unwrap(), Some(3_000_000));
        assert_eq!(db.resume_point(keep).unwrap(), Some(3_100_000));
    }

    /// A song that is removed is written down as removed in the same step, and the
    /// list survives the database being opened again.
    /// What was corrected of a song goes with it to the row that takes it over, where
    /// that row has nothing corrected of its own, and back when that is undone; a
    /// correction the file's tag catches up with is let go when the file is scanned.
    #[test]
    fn corrections_go_with_an_absorbed_song_and_settle_on_a_scan() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/a.flac", None),
                sample_track("/m/b.flac", None),
            ])
            .unwrap();
        let (gone, keep) = (ids[0], ids[1]);
        let fix = Correction {
            album: Some("Right".into()),
            disc: Some(None),
            ..Correction::default()
        };
        assert_eq!(
            db.set_corrections(&[(gone, fix.clone()), (999, fix.clone())])
                .unwrap(),
            [Some(true), None]
        );
        let (kept, undo) = db.absorb_track_undoable(keep, gone).unwrap().unwrap();
        assert_eq!(kept.correction.as_ref(), Some(&fix));
        db.undo_absorb(&undo).unwrap().expect("undone");
        assert_eq!(
            db.get_track(keep).unwrap().unwrap().correction,
            Some(Correction::default())
        );
        assert_eq!(db.get_track(gone).unwrap().unwrap().correction, Some(fix));
        // The file says "Right" now, and has no disc number: nothing is left.
        let mut retagged = sample_track("/m/a.flac", None);
        retagged.track.album = "Right".into();
        retagged.track.disc_no = None;
        db.upsert_tracks(&[retagged]).unwrap();
        assert_eq!(
            db.get_track(gone).unwrap().unwrap().correction,
            Some(Correction::default())
        );
    }

    /// Songs that were taken into the same row one after the other, by hand or by a
    /// scan, taken back in any order: the row has what it would have had without those,
    /// and the others' hearts, stars, dates, places and corrections stay. (The older of
    /// two links taken back took away the heart that the newer one had brought.)
    #[test]
    fn a_merge_undone_leaves_what_the_other_merges_brought() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        // What each song has: the row that stays, two linked by hand, one by a scan.
        let rows = |db: &mut Db, name: String, marked: u32| -> Vec<TrackId> {
            let tracks: Vec<StoredTrack> = (0..4)
                .map(|i| sample_track(&format!("/m/{name}/{i}.flac"), None))
                .collect();
            let ids = db.upsert_tracks(&tracks).unwrap();
            for (i, &id) in ids.iter().enumerate() {
                let at = i as i64;
                db.conn
                    .execute(
                        "UPDATE tracks SET added_at = ?2 WHERE id = ?1",
                        params![id, 1000 - 10 * (at * 7 % 4)],
                    )
                    .unwrap();
                if marked >> i & 1 == 0 {
                    continue;
                }
                db.set_favorite(&[id], true).unwrap();
                db.set_rating(&[id], 1 + i as u8).unwrap();
                db.record_play(id, 5000 + 10 * (at * 7 % 4)).unwrap();
                db.set_resume_point(id, Some(100_000 + i as u64), 6000 + 10 * (at * 3 % 4))
                    .unwrap();
                let album = Some(format!("Album {i}"));
                let fix = Correction {
                    album,
                    ..Correction::default()
                };
                db.set_corrections(&[(id, fix)]).unwrap();
            }
            ids
        };
        let has = |db: &Db, id: TrackId| {
            let row = db.get_track(id).unwrap().unwrap();
            let t = &row.track;
            (
                (t.favorite, t.rating, t.play_count),
                (t.last_played_at, t.added_at),
                db.resume_point(id).unwrap(),
                row.correction,
            )
        };
        let mut case = 0;
        for marked in 0..16 {
            for order in [[1, 2, 3], [1, 3, 2], [3, 1, 2]] {
                for back in [&[1][..], &[2], &[1, 2], &[2, 1]] {
                    case += 1;
                    let (ids, twins) = (
                        rows(&mut db, format!("{case}"), marked),
                        rows(&mut db, format!("{case} twin"), marked),
                    );
                    let own: Vec<_> = twins.iter().map(|&id| has(&db, id)).collect();
                    let mut undo = HashMap::new();
                    for from in order {
                        if from == 3 {
                            db.absorb_track(ids[0], ids[from]).unwrap().unwrap();
                        } else {
                            let (_, how) = db
                                .absorb_track_undoable(ids[0], ids[from])
                                .unwrap()
                                .unwrap();
                            undo.insert(from, how);
                        }
                        if !back.contains(&from) {
                            db.absorb_track(twins[0], twins[from]).unwrap().unwrap();
                        }
                    }
                    for from in back {
                        db.undo_absorb(&undo[from]).unwrap().expect("undone");
                        assert_eq!(has(&db, ids[*from]), own[*from], "{marked:b} {order:?}");
                    }
                    assert_eq!(
                        has(&db, ids[0]),
                        has(&db, twins[0]),
                        "marked {marked:04b}, taken in {order:?}, taken back {back:?}"
                    );
                }
            }
        }
    }

    /// A correction that comes to a row whose file says so itself is none: kept, it
    /// would be laid over the tag the file is given next, which nobody corrected.
    #[test]
    fn a_correction_that_the_file_it_comes_to_agrees_with_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let right = |path: &str| {
            let mut row = sample_track(path, None);
            (row.track.album, row.track.genre) = ("Right".into(), "Ballad".into());
            row
        };
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/a.flac", None),
                right("/m/b.flac"),
                sample_track("/m/c.flac", None),
                right("/m/d.flac"),
            ])
            .unwrap();
        let fix = Correction {
            album: Some("Right".into()),
            genre: Some("Ballad".into()),
            year: Some(None),
            ..Correction::default()
        };
        db.set_corrections(&[(ids[0], fix.clone()), (ids[2], fix.clone())])
            .unwrap();
        let left = Correction {
            year: Some(None),
            ..Correction::default()
        };
        // (Both ways of putting two rows together: the new row stays, or the old one.)
        let kept = db.absorb_track(ids[1], ids[0]).unwrap().unwrap();
        assert_eq!(kept.correction.as_ref(), Some(&left));
        let kept = db.relink_track(ids[2], ids[3]).unwrap().unwrap();
        assert_eq!(kept.correction.as_ref(), Some(&left));
        // What was corrected of the row that came goes to the one that stays, too.
        let more = db
            .upsert_tracks(&[
                sample_track("/m/e.flac", None),
                sample_track("/m/f.flac", None),
            ])
            .unwrap();
        db.set_corrections(&[(more[1], fix.clone())]).unwrap();
        let kept = db.relink_track(more[0], more[1]).unwrap().unwrap();
        assert_eq!(kept.correction, Some(fix));
    }

    /// A missing song that was linked to another file has its own file back, as a row a
    /// scan made: the link taken back, what was corrected of the song is on that row,
    /// unless that one was corrected itself since.
    #[test]
    fn a_correction_goes_to_the_row_of_the_file_that_came_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let fix = |album: &str| Correction {
            album: Some(album.into()),
            genre: Some("Ballad".into()),
            ..Correction::default()
        };
        for (at, corrected_since) in [("one", false), ("two", true)] {
            let (gone_path, keep_path) = (format!("/m/{at}.flac"), format!("/m/{at}-b.flac"));
            let ids = db
                .upsert_tracks(&[
                    sample_track(&gone_path, None),
                    sample_track(&keep_path, None),
                ])
                .unwrap();
            let (gone, keep) = (ids[0], ids[1]);
            db.set_corrections(&[(gone, fix("Right"))]).unwrap();
            let (_, undo) = db.absorb_track_undoable(keep, gone).unwrap().unwrap();
            // The file is back, and says "Ballad" itself by now.
            let mut returned = sample_track(&gone_path, None);
            returned.track.genre = "Ballad".into();
            let came = db.upsert_tracks(&[returned]).unwrap()[0];
            assert_ne!(came, gone);
            if corrected_since {
                db.set_corrections(&[(came, fix("Mine"))]).unwrap();
            }
            let (back, kept) = db.undo_absorb(&undo).unwrap().expect("undone");
            assert_eq!(back.track.id, came);
            let expected = Correction {
                album: Some(if corrected_since { "Mine" } else { "Right" }.into()),
                ..Correction::default()
            };
            assert_eq!(back.correction, Some(expected));
            assert_eq!(kept.correction, Some(Correction::default()));
        }
    }

    /// A song of which any one detail was corrected holds something of the listener's.
    #[test]
    fn a_corrected_song_is_one_of_the_marked_ones_of_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let root = db.insert_root(Path::new("/m")).unwrap();
        let text = || Some("Other".to_string());
        let none = Correction::default;
        let corrections = [
            none(),
            Correction {
                title: text(),
                ..none()
            },
            Correction {
                artist: text(),
                ..none()
            },
            Correction {
                album: text(),
                ..none()
            },
            Correction {
                album_artist: text(),
                ..none()
            },
            Correction {
                genre: text(),
                ..none()
            },
            Correction {
                year: Some(None),
                ..none()
            },
            Correction {
                disc: Some(None),
                ..none()
            },
            Correction {
                track: Some(None),
                ..none()
            },
        ];
        let rows: Vec<StoredTrack> = (0..corrections.len())
            .map(|n| sample_track(&format!("/m/{n}.flac"), Some(root)))
            .collect();
        let ids = db.upsert_tracks(&rows).unwrap();
        let fixes: Vec<(TrackId, Correction)> = ids.iter().copied().zip(corrections).collect();
        db.set_corrections(&fixes).unwrap();
        let mut marked = db.marked_tracks_of_root(root).unwrap();
        marked.sort_unstable();
        assert_eq!(marked, ids[1..], "all but the first");
    }

    #[test]
    fn removed_files_are_remembered_with_the_removal() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, gone, also_gone) = {
            let mut db = Db::open(&db_path(&dir)).unwrap().db;
            let ids = db
                .upsert_tracks(&[
                    sample_track("/music/kept.flac", None),
                    sample_track("/music/gone.flac", None),
                    sample_track("/music/also gone.flac", None),
                ])
                .unwrap();
            assert!(db.removed_files().unwrap().is_empty());
            db.delete_tracks_remembering(&[
                (ids[1], PathBuf::from("/music/gone.flac")),
                (ids[2], PathBuf::from("/music/also gone.flac")),
            ])
            .unwrap();
            // The same file removed twice is on the list once.
            db.delete_tracks_remembering(&[(ids[1], PathBuf::from("/music/gone.flac"))])
                .unwrap();
            (ids[0], ids[1], ids[2])
        };
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        assert!(db.get_track(kept).unwrap().is_some());
        assert!(db.get_track(gone).unwrap().is_none());
        assert!(db.get_track(also_gone).unwrap().is_none());
        let mut removed = db.removed_files().unwrap();
        removed.sort();
        assert_eq!(
            removed,
            [
                PathBuf::from("/music/also gone.flac"),
                PathBuf::from("/music/gone.flac")
            ]
        );
        db.forget_removed_files(&[
            PathBuf::from("/music/gone.flac"),
            PathBuf::from("/music/never there.flac"),
        ])
        .unwrap();
        assert_eq!(
            db.removed_files().unwrap(),
            [PathBuf::from("/music/also gone.flac")]
        );
    }

    /// The folder the library lives in has moved (an iPhone app after an update): what
    /// was removed from the library moves with the tracks, or it would be back.
    #[test]
    fn removed_files_follow_the_library_when_its_folder_moves() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let old = "/var/mobile/Containers/Data/Application/AAAA/Documents";
        let new = "/var/mobile/Containers/Data/Application/BBBB/Documents";
        assert_eq!(db.follow_home(Path::new(old), "sheets").unwrap(), 0);
        let ids = db
            .upsert_tracks(&[
                sample_track(&format!("{old}/Album/kept.flac"), None),
                sample_track(&format!("{old}/Album/gone.flac"), None),
                sample_track("/elsewhere/also gone.flac", None),
            ])
            .unwrap();
        db.delete_tracks_remembering(&[
            (ids[1], PathBuf::from(format!("{old}/Album/gone.flac"))),
            (ids[2], PathBuf::from("/elsewhere/also gone.flac")),
        ])
        .unwrap();

        // One track and one removed file lie below the folder that moved.
        assert_eq!(db.follow_home(Path::new(new), "sheets").unwrap(), 2);
        let mut removed = db.removed_files().unwrap();
        removed.sort();
        assert_eq!(
            removed,
            [
                PathBuf::from("/elsewhere/also gone.flac"),
                PathBuf::from(format!("{new}/Album/gone.flac")),
            ]
        );
        assert_eq!(
            db.get_track(ids[0]).unwrap().unwrap().track.path,
            PathBuf::from(format!("{new}/Album/kept.flac"))
        );
    }

    /// The current migration list plus one more step, to simulate a future upgrade.
    fn with_next(next: &'static str) -> Vec<&'static str> {
        let mut list = MIGRATIONS.to_vec();
        list.push(next);
        list
    }

    fn db_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(DB_FILE_NAME)
    }

    #[test]
    fn measured_loudness_belongs_to_one_state_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let mut row = sample_track("/Music/a.flac", None);
        let id = db.upsert_tracks(std::slice::from_ref(&row)).unwrap()[0];
        assert_eq!(db.get_track(id).unwrap().unwrap().track.measured, None);
        let values = ReplayGainTags {
            track_gain_db: Some(-3.25),
            track_peak: Some(0.5),
            album_gain_db: None,
            album_peak: None,
        };
        // A track that does not exist is skipped, not an error.
        db.set_loudness(&[
            (id, row.track.mtime_ns, row.track.file_size, values),
            (id + 100, 1, 1, values),
        ])
        .unwrap();
        assert_eq!(
            db.get_track(id).unwrap().unwrap().track.measured,
            Some(values)
        );
        assert_eq!(db.load_tracks().unwrap()[0].track.measured, Some(values));
        // Measured again, with album values: the row is replaced.
        let with_album = ReplayGainTags {
            album_gain_db: Some(-2.0),
            album_peak: Some(0.75),
            ..values
        };
        db.set_loudness(&[(id, row.track.mtime_ns, row.track.file_size, with_album)])
            .unwrap();
        assert_eq!(
            db.get_track(id).unwrap().unwrap().track.measured,
            Some(with_album)
        );
        // The file changed: what was measured before no longer applies.
        row.track.mtime_ns += 1;
        assert_eq!(db.upsert_tracks(std::slice::from_ref(&row)).unwrap(), [id]);
        assert_eq!(db.get_track(id).unwrap().unwrap().track.measured, None);
        // Measured anew, forgotten on request, and gone with the track.
        db.set_loudness(&[(id, row.track.mtime_ns, row.track.file_size, values)])
            .unwrap();
        assert_eq!(
            db.get_track(id).unwrap().unwrap().track.measured,
            Some(values)
        );
        assert_eq!(db.clear_loudness().unwrap(), 1);
        assert_eq!(db.get_track(id).unwrap().unwrap().track.measured, None);
        db.set_loudness(&[(id, row.track.mtime_ns, row.track.file_size, values)])
            .unwrap();
        db.delete_tracks(&[id]).unwrap();
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM loudness", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn fresh_create_then_reopen_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        {
            let opened = Db::open(&path).unwrap();
            assert!(opened.recovered_corrupt_db.is_none());
            assert!(opened.migrated_from.is_none());
            let mut db = opened.db;
            assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as u32);
            let root = db.insert_root(Path::new("/Music")).unwrap();
            let ids = db
                .upsert_tracks(&[sample_track("/Music/a.flac", Some(root))])
                .unwrap();
            assert_eq!(ids.len(), 1);
            db.kv_set("volume", "0.8").unwrap();
        }
        let opened = Db::open(&path).unwrap();
        assert!(opened.recovered_corrupt_db.is_none());
        assert!(opened.migrated_from.is_none());
        let db = opened.db;
        let tracks = db.load_tracks().unwrap();
        assert_eq!(tracks.len(), 1);
        let mut expected = sample_track("/Music/a.flac", Some(1));
        expected.track.id = tracks[0].track.id;
        // (Read from the database: nothing corrected of it.)
        expected.correction = Some(Correction::default());
        assert_eq!(tracks[0], expected);
        assert_eq!(db.kv_get("volume").unwrap().as_deref(), Some("0.8"));
        assert_eq!(db.roots().unwrap()[0].path, PathBuf::from("/Music"));
        // No backup is made when nothing was migrated.
        assert!(!sibling(&path, ".bak-v1").exists());
    }

    #[test]
    fn upsert_keeps_user_columns_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let id = db
            .upsert_tracks(&[sample_track("/m/a.flac", None)])
            .unwrap()[0];
        db.set_favorite(&[id], true).unwrap();
        assert!(db.record_play(id, 42).unwrap());

        let mut changed = sample_track("/m/a.flac", None);
        changed.track.title = "새 제목".into();
        changed.track.file_size = 1;
        let id2 = db.upsert_tracks(&[changed]).unwrap()[0];
        assert_eq!(id, id2);
        let row = db.get_track(id).unwrap().unwrap().track;
        assert_eq!(row.title, "새 제목");
        assert_eq!(row.file_size, 1);
        assert!(row.favorite);
        assert_eq!(row.play_count, 1);
        assert_eq!(row.last_played_at, Some(42));
        assert_eq!(row.added_at, 1_700_000_000);
    }

    #[test]
    fn corrupt_file_is_moved_aside_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let garbage: Vec<u8> = (0..8192u32).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&path, &garbage).unwrap();

        let opened = Db::open(&path).unwrap();
        let aside = opened
            .recovered_corrupt_db
            .expect("corruption must be reported");
        assert!(
            aside
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("library.db.corrupt-")
        );
        assert_eq!(fs::read(&aside).unwrap(), garbage);
        // The replacement is a working, empty database.
        assert!(opened.db.load_tracks().unwrap().is_empty());
        opened.db.kv_set("k", "v").unwrap();
    }

    /// Indexes that do not agree with their tables (two whose places were swapped)
    /// are made anew: the library is kept, not replaced by an empty one.
    #[test]
    fn a_database_whose_indexes_are_wrong_is_repaired_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        {
            let mut db = Db::open(&path).unwrap().db;
            let rows: Vec<_> = (0..300)
                .map(|i| sample_track(&format!("/m/{i}.flac"), None))
                .collect();
            db.upsert_tracks(&rows).unwrap();
            db.create_playlist("mix", 1).unwrap();
            db.checkpoint().unwrap();
        }
        {
            let conn = Connection::open(&path).unwrap();
            let indexes: Vec<(String, i64)> = conn
                .prepare(
                    "SELECT name, rootpage FROM sqlite_master \
                     WHERE type = 'index' AND sql IS NOT NULL ORDER BY name",
                )
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<SqlResult<_>>()
                .unwrap();
            let tracks = indexes
                .iter()
                .find(|(name, _)| name.contains("tracks"))
                .expect("an index of the tracks");
            let other = indexes
                .iter()
                .find(|(name, _)| !name.contains("tracks"))
                .expect("an index of another table");
            conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
            for ((name, _), (_, root)) in [(tracks, other), (other, tracks)] {
                conn.execute(
                    "UPDATE sqlite_master SET rootpage = ?2 WHERE name = ?1",
                    params![name, root],
                )
                .unwrap();
            }
        }
        let opened = Db::open(&path).unwrap();
        assert!(opened.recovered_corrupt_db.is_none(), "not moved aside");
        assert_eq!(opened.db.load_tracks().unwrap().len(), 300);
        assert_eq!(opened.db.playlists().unwrap().len(), 1);
        let check: String = opened
            .db
            .conn
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
    }

    #[test]
    fn truncated_database_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        {
            let mut db = Db::open(&path).unwrap().db;
            let rows: Vec<_> = (0..500)
                .map(|i| sample_track(&format!("/m/{i}.flac"), None))
                .collect();
            db.upsert_tracks(&rows).unwrap();
            db.checkpoint().unwrap();
        }
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.len() > 8192);
        // Keep the header page but cut the file in the middle of the b-tree.
        fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        let opened = Db::open(&path).unwrap();
        assert!(opened.recovered_corrupt_db.is_some());
        assert!(opened.db.load_tracks().unwrap().is_empty());
    }

    #[test]
    fn migration_makes_backup_and_reports_old_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let current = MIGRATIONS.len() as u32;
        {
            let mut db = Db::open(&path).unwrap().db;
            db.upsert_tracks(&[sample_track("/m/a.flac", None)])
                .unwrap();
        }
        let next = "ALTER TABLE tracks ADD COLUMN mood INTEGER NOT NULL DEFAULT 0;";
        let opened = Db::open_with_migrations(&path, &with_next(next)).unwrap();
        assert_eq!(opened.migrated_from, Some(current));
        assert_eq!(opened.db.schema_version().unwrap(), current + 1);
        assert_eq!(opened.db.load_tracks().unwrap().len(), 1);
        let backup = sibling(&path, &format!(".bak-v{current}"));
        assert!(backup.exists());
        // The backup is a complete database of the old version.
        let old = Connection::open(&backup).unwrap();
        let v: u32 = old
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, current);
        let n: i64 = old
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn v1_database_is_upgraded_in_place() {
        // A database as written by the first release: schema v1, rows inserted with
        // plain SQL (the current code cannot write that shape any more).
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        {
            let old = Db::open_with_migrations(&path, &[SCHEMA_V1]).unwrap().db;
            old.conn
                .execute_batch(
                    "INSERT INTO roots (path) VALUES (x'2f4d75736963');
                     INSERT INTO tracks (path, root_id, title, artist, album_artist, album,
                         album_key, genre, duration_ms, codec, container, sample_rate,
                         channels, file_size, mtime_ns, art_id, favorite, play_count, added_at)
                     VALUES (x'2f4d757369632f612e666c6163', 1, '밤편지', '아이유', '', 'Palette',
                         -42, 'K-Pop', 253000, 'FLAC', 'FLAC', 44100, 2, 1234, 5678,
                         '0123456789abcdef', 1, 7, 1700000000);
                     INSERT INTO playlists (name, created_at) VALUES ('mix', 1);
                     INSERT INTO playlist_items (playlist_id, track_id, position) VALUES (1, 1, 0);
                     INSERT INTO kv (key, value) VALUES ('volume', '0.5');",
                )
                .unwrap();
            assert_eq!(old.schema_version().unwrap(), 1);
        }

        let opened = Db::open(&path).unwrap();
        assert_eq!(opened.migrated_from, Some(1));
        assert!(opened.recovered_corrupt_db.is_none());
        assert!(sibling(&path, ".bak-v1").exists());
        let mut db = opened.db;
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as u32);
        let tracks = db.load_tracks().unwrap();
        assert_eq!(tracks.len(), 1);
        let t = &tracks[0];
        assert_eq!(t.track.path, PathBuf::from("/Music/a.flac"));
        assert_eq!(t.track.title, "밤편지");
        assert_eq!(t.track.album_key, (-42i64).cast_unsigned());
        assert_eq!(t.track.art_id.as_deref(), Some("0123456789abcdef"));
        assert!(t.track.favorite);
        assert_eq!(t.track.play_count, 7);
        assert!(
            !t.art_from_folder,
            "old rows start as 'not known to be folder art'"
        );
        assert_eq!(db.all_playlist_items().unwrap(), vec![(1, 1, 1)]);
        assert_eq!(db.kv_get("volume").unwrap().as_deref(), Some("0.5"));
        let roots = db.roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, PathBuf::from("/Music"));
        assert_eq!(roots[0].unconfirmed_after, None);
        db.set_root_unconfirmed(roots[0].id, Some(41)).unwrap();
        assert_eq!(db.roots().unwrap()[0].unconfirmed_after, Some(41));
        db.set_root_unconfirmed(roots[0].id, None).unwrap();
        assert_eq!(db.roots().unwrap()[0].unconfirmed_after, None);
        // The upgraded database takes current writes.
        let mut row = sample_track("/Music/b.flac", Some(1));
        row.art_from_folder = true;
        let id = db.upsert_tracks(&[row]).unwrap()[0];
        assert!(db.get_track(id).unwrap().unwrap().art_from_folder);
        // Opening again does not migrate again.
        drop(db);
        assert_eq!(Db::open(&path).unwrap().migrated_from, None);
    }

    #[test]
    fn failing_migration_restores_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let current = MIGRATIONS.len() as u32;
        {
            let mut db = Db::open(&path).unwrap().db;
            db.upsert_tracks(&[sample_track("/m/a.flac", None)])
                .unwrap();
            db.kv_set("marker", "before").unwrap();
        }
        // The first statement succeeds, the second fails: the whole step must roll back.
        let broken = "ALTER TABLE tracks ADD COLUMN mood INTEGER; \
                      INSERT INTO table_that_does_not_exist VALUES (1);";
        let err = match Db::open_with_migrations(&path, &with_next(broken)) {
            Ok(_) => panic!("migration must fail"),
            Err(err) => err,
        };
        match err {
            DbError::MigrationFailed {
                from, to, restored, ..
            } => {
                assert_eq!((from, to), (current, current + 1));
                assert!(restored);
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(sibling(&path, &format!(".bak-v{current}")).exists());

        // The original database is intact and opens with the current migration list.
        let opened = Db::open(&path).unwrap();
        assert!(opened.recovered_corrupt_db.is_none());
        assert!(opened.migrated_from.is_none());
        assert_eq!(opened.db.schema_version().unwrap(), current);
        assert_eq!(opened.db.load_tracks().unwrap().len(), 1);
        assert_eq!(
            opened.db.kv_get("marker").unwrap().as_deref(),
            Some("before")
        );
    }

    /// Writes that are still only in the write-ahead log while another connection holds
    /// an older snapshot open (so no checkpoint can fold them into the main file).
    fn with_unfolded_writes(path: &Path) -> (Db, Connection) {
        let mut writer = Db::open(path).unwrap().db;
        writer
            .upsert_tracks(&[sample_track("/m/a.flac", None)])
            .unwrap();
        writer.kv_set("marker", "before").unwrap();
        let reader = Connection::open(path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let n: i64 = reader
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        writer
            .upsert_tracks(&[sample_track("/m/b.flac", None)])
            .unwrap();
        writer.kv_set("marker", "latest").unwrap();
        (writer, reader)
    }

    #[test]
    fn a_failed_upgrade_beside_a_reader_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let current = MIGRATIONS.len() as u32;
        let (writer, reader) = with_unfolded_writes(&path);

        let broken = "ALTER TABLE tracks ADD COLUMN mood INTEGER; \
                      INSERT INTO table_that_does_not_exist VALUES (1);";
        let started = std::time::Instant::now();
        match Db::open_with_migrations(&path, &with_next(broken)) {
            Err(DbError::MigrationFailed { restored, .. }) => assert!(restored),
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("migration must fail"),
        }
        // No waiting for the reader to let go.
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        // The reader's connection still works, and nothing written is lost.
        let n: i64 = reader
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the reader keeps its snapshot");
        reader.execute_batch("COMMIT").unwrap();
        assert_eq!(writer.kv_get("marker").unwrap().as_deref(), Some("latest"));
        drop((writer, reader));
        let db = Db::open(&path).unwrap().db;
        assert_eq!(db.schema_version().unwrap(), current);
        assert_eq!(db.load_tracks().unwrap().len(), 2);
        assert_eq!(db.kv_get("marker").unwrap().as_deref(), Some("latest"));
        // And the backup holds the latest writes too.
        let backup = Connection::open(sibling(&path, &format!(".bak-v{current}"))).unwrap();
        let marker: String = backup
            .query_row("SELECT value FROM kv WHERE key = 'marker'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(marker, "latest");
    }

    #[test]
    fn an_upgrade_beside_a_reader_keeps_the_latest_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let current = MIGRATIONS.len() as u32;
        let (writer, reader) = with_unfolded_writes(&path);
        // A leftover of an interrupted backup is replaced, not an obstacle.
        fs::write(sibling(&path, &format!(".bak-v{current}.partial")), b"junk").unwrap();

        let next = "ALTER TABLE tracks ADD COLUMN mood INTEGER NOT NULL DEFAULT 0;";
        let opened = Db::open_with_migrations(&path, &with_next(next)).unwrap();
        assert_eq!(opened.migrated_from, Some(current));
        assert_eq!(opened.db.load_tracks().unwrap().len(), 2);
        assert_eq!(
            opened.db.kv_get("marker").unwrap().as_deref(),
            Some("latest")
        );
        assert!(!sibling(&path, &format!(".bak-v{current}.partial")).exists());
        let backup = Connection::open(sibling(&path, &format!(".bak-v{current}"))).unwrap();
        let (v, n): (u32, i64) = (
            backup
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap(),
            backup
                .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
                .unwrap(),
        );
        assert_eq!((v, n), (current, 2));
        // The other connections see the upgrade once they start a new read.
        reader.execute_batch("COMMIT").unwrap();
        let rating: i64 = reader
            .query_row("SELECT SUM(rating) FROM tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rating, 0);
        drop((writer, reader));
    }

    #[test]
    fn an_upgrade_waits_for_no_writer_and_changes_nothing_when_it_cannot_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let current = MIGRATIONS.len() as u32;
        {
            let db = Db::open(&path).unwrap().db;
            db.kv_set("marker", "before").unwrap();
        }
        // Another connection is in the middle of writing and does not finish in time.
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute("UPDATE kv SET value = 'theirs' WHERE key = 'marker'", [])
            .unwrap();
        let next = "ALTER TABLE tracks ADD COLUMN mood INTEGER NOT NULL DEFAULT 0;";
        assert!(matches!(
            Db::open_with_migrations(&path, &with_next(next)),
            Err(DbError::Sqlite(_))
        ));
        // Their write goes through; the database is still the old version.
        writer.execute_batch("COMMIT").unwrap();
        drop(writer);
        let db = Db::open(&path).unwrap().db;
        assert_eq!(db.schema_version().unwrap(), current);
        assert_eq!(db.kv_get("marker").unwrap().as_deref(), Some("theirs"));
    }

    #[test]
    fn unopenable_but_healthy_database_is_left_alone() {
        // A healthy database that cannot be opened for a reason other than corruption:
        // a directory sits where SQLite needs to create its write-ahead log.
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        {
            let mut db = Db::open(&path).unwrap().db;
            db.upsert_tracks(&[sample_track("/m/a.flac", None)])
                .unwrap();
            db.kv_set("marker", "precious").unwrap();
        }
        let healthy = fs::read(&path).unwrap();
        let wal = sibling(&path, "-wal");
        let _ = fs::remove_file(&wal);
        fs::create_dir(&wal).unwrap();

        match Db::open(&path) {
            Err(DbError::Sqlite(err)) => assert!(!is_corruption(&err), "{err}"),
            Err(other) => panic!("unexpected error kind: {other}"),
            Ok(_) => panic!("the database cannot be opened in this state"),
        }
        // Nothing was renamed or rewritten.
        assert_eq!(fs::read(&path).unwrap(), healthy);
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.contains("corrupt")),
            "nothing may be moved aside: {names:?}"
        );

        // Once the obstacle is gone the data is all there.
        fs::remove_dir(&wal).unwrap();
        let opened = Db::open(&path).unwrap();
        assert!(opened.recovered_corrupt_db.is_none());
        assert_eq!(opened.db.load_tracks().unwrap().len(), 1);
        assert_eq!(
            opened.db.kv_get("marker").unwrap().as_deref(),
            Some("precious")
        );
    }

    #[test]
    fn only_corruption_codes_count_as_corruption() {
        let failure = |code: std::ffi::c_int| {
            rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
        };
        assert!(is_corruption(&failure(rusqlite::ffi::SQLITE_CORRUPT)));
        assert!(is_corruption(&failure(rusqlite::ffi::SQLITE_NOTADB)));
        for code in [
            rusqlite::ffi::SQLITE_CANTOPEN,
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_READONLY,
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_PERM,
            rusqlite::ffi::SQLITE_NOMEM,
        ] {
            assert!(!is_corruption(&failure(code)), "code {code}");
        }
        assert!(!is_corruption(&rusqlite::Error::QueryReturnedNoRows));
    }

    #[test]
    fn newer_schema_is_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        {
            let next = "CREATE TABLE future (x INTEGER);";
            Db::open_with_migrations(&path, &with_next(next)).unwrap();
        }
        let current = MIGRATIONS.len() as u32;
        match Db::open(&path) {
            Err(DbError::NewerSchema { found, supported }) => {
                assert_eq!((found, supported), (current + 1, current));
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("must refuse a newer schema"),
        }
        assert!(path.exists());
        assert!(Db::open_with_migrations(&path, &with_next("SELECT 1;")).is_ok());
    }

    #[test]
    fn deleting_tracks_cascades() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let root = db.insert_root(Path::new("/Music")).unwrap();
        let ids = db
            .upsert_tracks(&[
                sample_track("/Music/a.flac", Some(root)),
                sample_track("/Music/b.flac", Some(root)),
                sample_track("/elsewhere/c.flac", None),
            ])
            .unwrap();
        let playlist = db.create_playlist("mix", 1).unwrap();
        assert_eq!(
            db.append_playlist_items(playlist, &[ids[0], ids[1], ids[2], 9999])
                .unwrap(),
            3
        );
        db.record_play(ids[0], 10).unwrap();
        db.record_play(ids[2], 11).unwrap();
        db.save_session(
            Some(&[(7, ids[0]), (8, 9999), (u64::MAX, ids[2])][..]),
            &[("test_session", "{}")],
        )
        .unwrap();
        assert_eq!(
            db.load_queue().unwrap(),
            vec![(7, ids[0]), (u64::MAX, ids[2])]
        );

        db.delete_tracks(&[ids[0]]).unwrap();
        assert_eq!(db.all_playlist_items().unwrap().len(), 2);
        assert_eq!(db.recent_plays(10).unwrap(), vec![ids[2]]);
        assert_eq!(db.load_queue().unwrap(), vec![(u64::MAX, ids[2])]);

        // Removing the root removes its remaining track and that track's references.
        assert!(db.delete_root_with_tracks(root).unwrap());
        let left = db.load_tracks().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].track.id, ids[2]);
        let items = db.all_playlist_items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].2, ids[2]);
    }

    #[test]
    fn unreferenced_delete_spares_favourites_and_playlist_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/plain.flac", None),
                sample_track("/m/favourite.flac", None),
                sample_track("/m/listed.flac", None),
            ])
            .unwrap();
        db.set_favorite(&[ids[1]], true).unwrap();
        let playlist = db.create_playlist("p", 1).unwrap();
        db.append_playlist_items(playlist, &[ids[2]]).unwrap();

        let deleted = db
            .delete_unreferenced_tracks(&[ids[0], ids[1], ids[2], 4242])
            .unwrap();
        assert_eq!(deleted, vec![ids[0]]);
        let left: Vec<TrackId> = db
            .load_tracks()
            .unwrap()
            .iter()
            .map(|t| t.track.id)
            .collect();
        assert_eq!(left, vec![ids[1], ids[2]]);
    }

    /// A print is of one state of a file: when the track is read again from a file
    /// that changed, the print is none until a new one is made.
    #[test]
    fn a_print_is_of_one_state_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let mut first = sample_track("/m/a.flac", None);
        first.track.mtime_ns = 5;
        first.track.file_size = 100;
        let a = db.upsert_tracks(&[first.clone()]).unwrap()[0];
        let b = db
            .upsert_tracks(&[sample_track("/m/b.flac", None)])
            .unwrap()[0];
        let wanted: Vec<TrackId> = db
            .tracks_without_print(0, 10)
            .unwrap()
            .iter()
            .map(|(id, ..)| *id)
            .collect();
        assert_eq!(wanted, [a, b]);
        assert_eq!(db.tracks_without_print(a, 10).unwrap().len(), 1);
        assert_eq!(db.print_of(a).unwrap(), None);

        // (A row for a track that is not there is passed over.)
        db.set_prints(&[(a, 5, 100, Some([7; 16])), (b + 100, 1, 1, Some([9; 16]))])
            .unwrap();
        assert_eq!(db.print_of(a).unwrap(), Some([7; 16]));
        let wanted = db.tracks_without_print(0, 10).unwrap();
        assert_eq!(wanted.len(), 1);
        assert_eq!(wanted[0].0, b);

        // The file changed: its print is of what it was.
        first.track.mtime_ns = 6;
        assert_eq!(db.upsert_tracks(&[first]).unwrap()[0], a);
        assert_eq!(db.print_of(a).unwrap(), None);
        assert_eq!(db.tracks_without_print(0, 10).unwrap().len(), 2);
        // A file no print can be made of is not asked for again.
        db.set_prints(&[(a, 6, 100, None)]).unwrap();
        assert_eq!(db.print_of(a).unwrap(), None);
        assert_eq!(db.tracks_without_print(0, 10).unwrap().len(), 1);
        // With the track its print goes.
        db.delete_tracks(&[a]).unwrap();
        assert_eq!(db.print_of(a).unwrap(), None);
    }

    /// Prints made another way than now are forgotten, to be made anew; prints kept
    /// before the way was written down are of the first way.
    #[test]
    fn prints_of_another_way_are_made_anew() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let mut track = sample_track("/m/a.flac", None);
        track.track.mtime_ns = 5;
        track.track.file_size = 100;
        let a = db.upsert_tracks(&[track]).unwrap()[0];
        db.set_prints(&[(a, 5, 100, Some([7; 16]))]).unwrap();

        assert!(!db.keep_prints_of(1).unwrap());
        assert_eq!(db.print_of(a).unwrap(), Some([7; 16]));
        assert_eq!(db.kv_get(PRINT_VERSION_KEY).unwrap().as_deref(), Some("1"));
        assert!(db.keep_prints_of(2).unwrap());
        assert_eq!(db.print_of(a).unwrap(), None);
        assert_eq!(db.tracks_without_print(0, 10).unwrap().len(), 1);
        assert!(!db.keep_prints_of(2).unwrap());
        assert_eq!(db.kv_get(PRINT_VERSION_KEY).unwrap().as_deref(), Some("2"));
    }

    /// Prints of a newer way than this build's (a newer build had the library) are
    /// left as they are, for that build, and not used here.
    #[test]
    fn prints_of_a_newer_way_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let mut db = Db::open(&path).unwrap().db;
        let mut track = sample_track("/m/a.flac", None);
        track.track.mtime_ns = 5;
        track.track.file_size = 100;
        let a = db.upsert_tracks(&[track]).unwrap()[0];
        db.set_prints(&[(a, 5, 100, Some([7; 16]))]).unwrap();
        db.kv_set(PRINT_VERSION_KEY, "3").unwrap();
        drop(db);

        let mut db = Db::open(&path).unwrap().db;
        assert!(!db.keep_prints_of(2).unwrap());
        assert_eq!(db.print_of(a).unwrap(), None, "not used");
        assert!(db.tracks_with_print(&[7; 16]).unwrap().is_empty());
        assert!(db.tracks_without_print(0, 10).unwrap().is_empty());
        db.set_prints(&[(a, 5, 100, Some([9; 16]))]).unwrap();
        drop(db);

        let mut db = Db::open(&path).unwrap().db;
        assert!(!db.keep_prints_of(3).unwrap());
        assert_eq!(db.print_of(a).unwrap(), Some([7; 16]), "left as it was");
        assert_eq!(db.kv_get(PRINT_VERSION_KEY).unwrap().as_deref(), Some("3"));
    }

    /// A busy database may let go; a constraint that was not met is not met again.
    #[test]
    fn only_errors_that_may_pass_are_transient() {
        let failure = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(is_transient(&failure(rusqlite::ffi::SQLITE_BUSY)));
        assert!(is_transient(&failure(rusqlite::ffi::SQLITE_LOCKED)));
        assert!(is_transient(&failure(rusqlite::ffi::SQLITE_FULL)));
        assert!(!is_transient(&failure(
            rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        )));
        assert!(!is_transient(&failure(
            rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
        )));
        assert!(!is_transient(&rusqlite::Error::QueryReturnedNoRows));
    }

    #[test]
    fn relink_takes_over_file_columns() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let old = db
            .upsert_tracks(&[sample_track("/m/old.flac", None)])
            .unwrap()[0];
        db.set_favorite(&[old], true).unwrap();
        db.record_play(old, 5).unwrap();
        let mut moved = sample_track("/m/sub/new.flac", None);
        moved.track.album_key = 77;
        moved.track.mtime_ns = 9;
        let new = db.upsert_tracks(&[moved]).unwrap()[0];
        assert_ne!(old, new);

        let relinked = db.relink_track(old, new).unwrap().unwrap().track;
        assert_eq!(relinked.id, old);
        assert_eq!(relinked.path, PathBuf::from("/m/sub/new.flac"));
        assert_eq!(relinked.album_key, 77);
        assert_eq!(relinked.mtime_ns, 9);
        assert!(relinked.favorite);
        assert_eq!(relinked.play_count, 1);
        assert!(db.get_track(new).unwrap().is_none());
        assert_eq!(db.load_tracks().unwrap().len(), 1);
    }

    #[test]
    fn relink_keeps_what_was_attached_to_the_new_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let old = db
            .upsert_tracks(&[sample_track("/m/old.flac", None)])
            .unwrap()[0];
        let other = db
            .upsert_tracks(&[sample_track("/m/other.flac", None)])
            .unwrap()[0];
        let mut moved = sample_track("/m/new.flac", None);
        moved.art_from_folder = true;
        let new = db.upsert_tracks(&[moved]).unwrap()[0];

        let playlist = db.create_playlist("p", 1).unwrap();
        db.append_playlist_items(playlist, &[old, new, other, new])
            .unwrap();
        db.save_session(
            Some(&[(1, new), (2, other), (3, old)][..]),
            &[("test_session", "{}")],
        )
        .unwrap();
        db.record_play(old, 100).unwrap();
        db.record_play(new, 200).unwrap();
        db.record_play(new, 300).unwrap();
        db.set_favorite(&[new], true).unwrap();

        let row = db.relink_track(old, new).unwrap().unwrap();
        assert_eq!(row.track.id, old);
        assert_eq!(row.track.path, PathBuf::from("/m/new.flac"));
        assert!(row.art_from_folder);
        assert!(row.track.favorite, "a favourite set on the new row is kept");
        assert_eq!(row.track.play_count, 3);
        assert_eq!(row.track.last_played_at, Some(300));
        assert!(db.get_track(new).unwrap().is_none());

        // Playlist entries, queue entries and history of the new row now belong to the
        // kept row, in their original places.
        let items: Vec<TrackId> = db
            .all_playlist_items()
            .unwrap()
            .into_iter()
            .map(|(_, _, track)| track)
            .collect();
        assert_eq!(items, vec![old, old, other, old]);
        assert_eq!(
            db.load_queue().unwrap(),
            vec![(1, old), (2, other), (3, old)]
        );
        assert_eq!(db.recent_plays(10).unwrap(), vec![old]);
        let plays: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM history WHERE track_id = ?1",
                params![old],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(plays, 3);
    }

    #[test]
    fn playlist_with_items_is_created_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/a.flac", None),
                sample_track("/m/b.flac", None),
            ])
            .unwrap();
        let (playlist, added) = db
            .create_playlist_with_items("가져온 목록", 5, &[ids[1], 999, ids[0], ids[1]])
            .unwrap();
        assert_eq!(added, 3);
        assert_eq!(
            db.playlists().unwrap(),
            vec![(playlist, "가져온 목록".to_string())]
        );
        let items: Vec<TrackId> = db
            .all_playlist_items()
            .unwrap()
            .into_iter()
            .map(|(_, _, track)| track)
            .collect();
        assert_eq!(items, vec![ids[1], ids[0], ids[1]]);

        // If filling the playlist fails, the playlist itself is not left behind.
        db.conn
            .execute_batch(
                "CREATE TRIGGER refuse_items BEFORE INSERT ON playlist_items
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
            )
            .unwrap();
        assert!(db.create_playlist_with_items("실패", 6, &ids).is_err());
        assert_eq!(db.playlists().unwrap().len(), 1);
    }

    /// How long a play was listened to is kept with the play that was counted last
    /// for its track, and comes along when plays of another record are merged in:
    /// taken where it is not known here, never put in the place of what is known.
    #[test]
    fn how_long_a_play_was_listened_to_is_kept_and_merged() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/a.flac", None),
                sample_track("/m/b.flac", None),
            ])
            .unwrap();
        // Nothing is counted yet: there is no play to note it for.
        assert!(!db.set_listened(ids[0], 1_000).unwrap());
        assert!(db.record_play(ids[0], 100).unwrap());
        assert!(db.record_play(ids[1], 200).unwrap());
        assert!(db.record_play(ids[0], 300).unwrap());
        assert_eq!(
            db.plays_since(0).unwrap(),
            [
                (ids[0], 100, None),
                (ids[1], 200, None),
                (ids[0], 300, None)
            ]
        );
        // The last play of the track, told twice as it goes on.
        assert!(db.set_listened(ids[0], 240_000).unwrap());
        assert!(db.set_listened(ids[0], 250_000).unwrap());
        assert_eq!(
            db.plays_since(0).unwrap(),
            [
                (ids[0], 100, None),
                (ids[1], 200, None),
                (ids[0], 300, Some(250_000))
            ]
        );
        // Another record: a play that is here without its time, one that is here with
        // it, and one that is new.
        let added = db
            .merge_plays(&[
                (ids[1], 200, Some(90_000)),
                (ids[0], 300, Some(1)),
                (ids[1], 150, Some(60_000)),
                (ids[0], 100, None),
            ])
            .unwrap();
        assert_eq!(added, 1);
        assert_eq!(
            db.plays_since(0).unwrap(),
            [
                (ids[0], 100, None),
                (ids[1], 150, Some(60_000)),
                (ids[1], 200, Some(90_000)),
                (ids[0], 300, Some(250_000))
            ]
        );
        // The same again changes nothing.
        assert_eq!(db.merge_plays(&[(ids[1], 200, Some(5))]).unwrap(), 0);
        assert_eq!(db.plays_since(0).unwrap().len(), 4);
    }

    /// A row of the history is known by its id outside the database (the play that
    /// is going on, whose time listened is still being written): plays that come in
    /// from another record leave every row that is here under its id, and the
    /// history still reads in the order of time, whatever order it was written in.
    #[test]
    fn plays_that_come_in_leave_the_rows_that_are_here_under_their_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/a.flac", None),
                sample_track("/m/b.flac", None),
                sample_track("/m/c.flac", None),
            ])
            .unwrap();
        let earlier = db.record_play_row(ids[2], 250).unwrap().unwrap();
        let going_on = db.record_play_row(ids[0], 300).unwrap().unwrap();
        // A play from long before, one of the same second as one here, a later one.
        let added = db
            .merge_plays(&[
                (ids[1], 100, Some(7_000)),
                (ids[1], 250, None),
                (ids[1], 400, None),
                (9_999, 120, None),
            ])
            .unwrap();
        assert_eq!(added, 3, "a play of a track that is not here is not one");
        assert!(
            db.set_listened_row(going_on, 5_000).unwrap(),
            "the play that goes on is where it was"
        );
        assert!(db.set_listened_row(earlier, 1_000).unwrap());
        assert_eq!(
            db.plays_since(0).unwrap(),
            [
                (ids[1], 100, Some(7_000)),
                (ids[2], 250, Some(1_000)),
                (ids[1], 250, None),
                (ids[0], 300, Some(5_000)),
                (ids[1], 400, None),
            ],
            "in the order of time; of one second, in the order they came"
        );
        assert_eq!(db.plays_since(300).unwrap().len(), 2);
        // What was played last is told by the time, not by which row came last.
        let again = db.merge_plays(&[(ids[2], 50, None)]).unwrap();
        assert_eq!(again, 1);
        assert_eq!(db.recent_plays(10).unwrap(), [ids[1], ids[0], ids[2]]);
        assert!(db.set_listened(ids[2], 2_000).unwrap());
        assert_eq!(
            db.plays_since(0).unwrap()[..3],
            [
                (ids[2], 50, None),
                (ids[1], 100, Some(7_000)),
                (ids[2], 250, Some(2_000)),
            ],
            "the play of the track that was counted last is its latest in time"
        );
    }

    /// A time listened that no play lasts (a damaged record, taken in as it was by an
    /// earlier version, or coming in now) is not known: read as none, not written,
    /// and a time that is known takes its place when plays come in.
    #[test]
    fn a_time_listened_that_no_play_lasts_is_not_known() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let id = db
            .upsert_tracks(&[sample_track("/m/a.flac", None)])
            .unwrap()[0];
        let damaged = db.record_play_row(id, 100).unwrap().unwrap();
        db.conn
            .execute(
                "UPDATE history SET listened_ms = ?2 WHERE id = ?1",
                params![damaged, i64::MAX],
            )
            .unwrap();
        let long = db.record_play_row(id, 200).unwrap().unwrap();
        assert!(db.set_listened_row(long, MAX_LISTENED_MS).unwrap());
        assert_eq!(
            db.plays_since(0).unwrap(),
            [(id, 100, None), (id, 200, Some(MAX_LISTENED_MS))]
        );
        let added = db
            .merge_plays(&[
                (id, 100, Some(u64::MAX)),
                (id, 300, Some(MAX_LISTENED_MS + 1)),
            ])
            .unwrap();
        assert_eq!(added, 1);
        assert_eq!(db.merge_plays(&[(id, 100, Some(61_000))]).unwrap(), 0);
        assert_eq!(
            db.plays_since(0).unwrap(),
            [
                (id, 100, Some(61_000)),
                (id, 200, Some(MAX_LISTENED_MS)),
                (id, 300, None)
            ]
        );
    }

    /// The history keeps so many plays: beyond that the oldest in time go, whether
    /// they were here or have just come in, and the rest stay under their ids.
    #[test]
    fn the_oldest_plays_go_when_the_history_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let id = db
            .upsert_tracks(&[sample_track("/m/a.flac", None)])
            .unwrap()[0];
        // A full history, written in one statement: plays at 1001 to 21000.
        db.conn
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2) \
                 INSERT INTO history (track_id, played_at) SELECT ?1, 1000 + i FROM n",
                params![id, HISTORY_KEEP_ROWS],
            )
            .unwrap();
        let row_of = |db: &Db, at: i64| -> Option<i64> {
            db.conn
                .query_row(
                    "SELECT id FROM history WHERE played_at = ?1",
                    params![at],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
        };
        let (second, last) = (row_of(&db, 1002).unwrap(), row_of(&db, 21_000).unwrap());
        // One from before all of them and one after: the two oldest go.
        assert_eq!(
            db.merge_plays(&[(id, 500, None), (id, 50_000, None)])
                .unwrap(),
            2
        );
        let count = |db: &Db| -> i64 {
            db.conn
                .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count(&db), HISTORY_KEEP_ROWS);
        assert_eq!(row_of(&db, 500), None);
        assert_eq!(row_of(&db, 1001), None);
        assert_eq!(row_of(&db, 1002), Some(second));
        assert_eq!(row_of(&db, 21_000), Some(last));
        assert!(row_of(&db, 50_000).is_some());
        // A play counted now: the oldest in time goes, not the one that came in last.
        let now = db.record_play_row(id, 60_000).unwrap().unwrap();
        assert_eq!(count(&db), HISTORY_KEEP_ROWS);
        assert_eq!(row_of(&db, 1002), None);
        assert!(row_of(&db, 50_000).is_some());
        assert_eq!(row_of(&db, 60_000), Some(now));
    }

    /// A play counted while the clock is behind every play the full history keeps
    /// (set back, or ahead when those were counted) is in the history all the same:
    /// the row it was given is there for its time listened, and the oldest of the
    /// others goes instead.
    #[test]
    fn a_play_counted_with_the_clock_behind_stays_in_a_full_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let id = db
            .upsert_tracks(&[sample_track("/m/a.flac", None)])
            .unwrap()[0];
        // A full history: plays at 1001 to 21000.
        db.conn
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2) \
                 INSERT INTO history (track_id, played_at) SELECT ?1, 1000 + i FROM n",
                params![id, HISTORY_KEEP_ROWS],
            )
            .unwrap();
        let row_of = |db: &Db, at: i64| -> Option<i64> {
            db.conn
                .query_row(
                    "SELECT id FROM history WHERE played_at = ?1",
                    params![at],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
        };
        let count = |db: &Db| -> i64 {
            db.conn
                .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
                .unwrap()
        };
        let row = db.record_play_row(id, 500).unwrap().unwrap();
        assert_eq!(row_of(&db, 500), Some(row), "the play just counted is kept");
        assert!(db.set_listened_row(row, 61_000).unwrap());
        assert_eq!(count(&db), HISTORY_KEEP_ROWS);
        assert_eq!(row_of(&db, 1001), None, "the oldest of the others went");
        assert!(row_of(&db, 1002).is_some());
        assert_eq!(db.plays_since(0).unwrap()[0], (id, 500, Some(61_000)));
        // The next one, the clock still behind: it stays, and the one before it is
        // now the oldest of the others.
        let next = db.record_play_row(id, 510).unwrap().unwrap();
        assert_eq!(row_of(&db, 510), Some(next));
        assert_eq!(count(&db), HISTORY_KEEP_ROWS);
        assert_eq!(row_of(&db, 500), None);
        assert!(row_of(&db, 1002).is_some());
        // Plays that come in from another record are no plays of now: the oldest go,
        // those that came in among them.
        assert_eq!(db.merge_plays(&[(id, 400, None)]).unwrap(), 1);
        assert_eq!(count(&db), HISTORY_KEEP_ROWS);
        assert_eq!(row_of(&db, 400), None);
        assert_eq!(row_of(&db, 510), Some(next));
    }

    /// A link made by hand is taken back by the rows that named the song (its plays,
    /// its places in playlists). Those rows are still the song's when plays have come
    /// in from another record meanwhile, when another song of the playlist was
    /// replaced by a sheet's tracks, and when the playlist was given its songs anew.
    #[test]
    fn a_link_is_taken_back_after_the_history_and_a_playlist_were_written_anew() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/missing.flac", None),
                sample_track("/m/found.flac", None),
                sample_track("/m/other.flac", None),
                sample_track("/m/image.flac", None),
                sample_track("/m/image.cue/01", None),
                sample_track("/m/image.cue/02", None),
            ])
            .unwrap();
        let (gone, keep, other, image) = (ids[0], ids[1], ids[2], ids[3]);
        let heirs = [ids[4], ids[5]];
        let (playlist, _) = db
            .create_playlist_with_items("목록", 5, &[gone, other, image, keep])
            .unwrap();
        db.record_play(gone, 100).unwrap();
        db.record_play(keep, 200).unwrap();
        let items = |db: &Db| -> Vec<(i64, TrackId)> {
            db.all_playlist_items()
                .unwrap()
                .into_iter()
                .map(|(_, item, track)| (item, track))
                .collect()
        };
        let before = items(&db);

        let (_, undo) = db.absorb_track_undoable(keep, gone).unwrap().unwrap();
        // Plays come in, another song of the list is replaced by a sheet's tracks,
        // and the list is given its songs again (the undo of a removal).
        assert_eq!(db.merge_plays(&[(other, 50, None)]).unwrap(), 1);
        db.hand_over_track(image, &heirs).unwrap();
        let handed = items(&db);
        assert_eq!(
            handed.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            [keep, other, heirs[0], heirs[1], keep]
        );
        for at in [0, 1] {
            assert_eq!(handed[at].0, before[at].0, "the rows that stay are kept");
        }
        assert_eq!(handed[4].0, before[3].0);
        assert!(
            db.replace_playlist_items(playlist, &[other, keep, heirs[0], keep, 9_999])
                .unwrap()
        );
        let replaced = items(&db);
        assert_eq!(
            replaced,
            [
                (before[1].0, other),
                (before[0].0, keep),
                (handed[2].0, heirs[0]),
                (before[3].0, keep),
            ],
            "each song keeps a row it had, in the order of its places"
        );

        db.undo_absorb(&undo).unwrap().unwrap();
        assert_eq!(
            items(&db).iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            [other, gone, heirs[0], keep],
            "the place that was the song's is the song's again"
        );
        assert_eq!(
            db.plays_since(0).unwrap(),
            [(other, 50, None), (gone, 100, None), (keep, 200, None)]
        );
    }

    /// A database of the version before plays had their time: its plays are kept, and
    /// none of them has one.
    #[test]
    fn plays_of_an_earlier_version_have_no_time_listened() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(&dir);
        let before = &MIGRATIONS[..7];
        let id = {
            let old = Db::open_with_migrations(&path, before).unwrap().db;
            assert_eq!(old.schema_version().unwrap(), 7);
            // (By its own columns: a row as it is written today has some that this
            // version did not know.)
            old.conn
                .execute_batch(
                    "INSERT INTO tracks (path, title, artist, album_artist, album, album_key,
                         genre, duration_ms, codec, container, sample_rate, channels,
                         file_size, mtime_ns, added_at)
                     VALUES (x'2f6d2f612e666c6163', 'A', '', '', '', 1, '', 1000, 'FLAC',
                         'FLAC', 44100, 2, 1, 1, 1);
                     INSERT INTO history (track_id, played_at)
                         SELECT id, 100 FROM tracks;",
                )
                .unwrap();
            old.conn
                .query_row("SELECT id FROM tracks", [], |row| row.get(0))
                .unwrap()
        };
        let db = Db::open(&path).unwrap().db;
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as u32);
        assert_eq!(db.plays_since(0).unwrap(), [(id, 100, None)]);
        assert!(db.set_listened(id, 42_000).unwrap());
        assert_eq!(db.plays_since(0).unwrap(), [(id, 100, Some(42_000))]);
    }

    #[test]
    fn replacing_a_playlist_is_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/m/a.flac", None),
                sample_track("/m/b.flac", None),
            ])
            .unwrap();
        let (playlist, _) = db
            .create_playlist_with_items("목록", 5, &[ids[0], ids[1]])
            .unwrap();
        let tracks = |db: &Db| -> Vec<TrackId> {
            db.all_playlist_items()
                .unwrap()
                .into_iter()
                .map(|(_, _, track)| track)
                .collect()
        };
        assert!(
            db.replace_playlist_items(playlist, &[ids[1], 999, ids[0]])
                .unwrap()
        );
        assert_eq!(tracks(&db), vec![ids[1], ids[0]]);
        assert!(!db.replace_playlist_items(playlist + 1, &ids).unwrap());

        // The second half fails: the playlist keeps what it had (not emptied, and the
        // songs that were to stay not moved). (A song that is in the list keeps its
        // row, so a row has to be added for the failure to come: a second place.)
        db.conn
            .execute_batch(
                "CREATE TRIGGER refuse_items BEFORE INSERT ON playlist_items
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
            )
            .unwrap();
        assert!(
            db.replace_playlist_items(playlist, &[ids[0], ids[0]])
                .is_err()
        );
        assert_eq!(tracks(&db), vec![ids[1], ids[0]]);
    }

    #[test]
    fn moving_a_track_changes_path_and_album_key_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let ids = db
            .upsert_tracks(&[
                sample_track("/private/var/m/a.flac", None),
                sample_track("/var/m/taken.flac", None),
            ])
            .unwrap();
        db.set_favorite(&[ids[0]], true).unwrap();
        assert!(
            db.move_track(ids[0], Path::new("/var/m/a.flac"), 99)
                .unwrap()
        );
        let row = db.get_track(ids[0]).unwrap().unwrap().track;
        assert_eq!(row.path, PathBuf::from("/var/m/a.flac"));
        assert_eq!(row.album_key, 99);
        assert!(row.favorite);
        // A path that another row already has is refused, and nothing changes.
        assert!(
            !db.move_track(ids[0], Path::new("/var/m/taken.flac"), 1)
                .unwrap()
        );
        assert_eq!(
            db.get_track(ids[0]).unwrap().unwrap().track.path,
            PathBuf::from("/var/m/a.flac")
        );
        assert!(!db.move_track(4242, Path::new("/var/m/x.flac"), 1).unwrap());

        db.set_tracks_art(&[
            (ids[0], Some("00000000000000aa".into()), true),
            (ids[1], None, false),
        ])
        .unwrap();
        let a = db.get_track(ids[0]).unwrap().unwrap();
        assert_eq!(a.track.art_id.as_deref(), Some("00000000000000aa"));
        assert!(a.art_from_folder);
        assert_eq!(db.get_track(ids[1]).unwrap().unwrap().track.art_id, None);
    }

    #[test]
    fn values_are_bound_not_interpolated() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open(&db_path(&dir)).unwrap().db;
        let nasty = "x'); DROP TABLE tracks; --";
        let mut t = sample_track("/m/'; DROP TABLE roots; --.flac", None);
        t.track.title = nasty.into();
        let id = db.upsert_tracks(&[t]).unwrap()[0];
        let playlist = db.create_playlist(nasty, 1).unwrap();
        db.kv_set(nasty, nasty).unwrap();
        assert_eq!(db.get_track(id).unwrap().unwrap().track.title, nasty);
        assert_eq!(db.playlists().unwrap(), vec![(playlist, nasty.to_string())]);
        assert_eq!(db.kv_get(nasty).unwrap().as_deref(), Some(nasty));
    }
    /// Of the copies made before upgrades the newest is kept; the older ones go when
    /// the database is opened. What is no such copy stays.
    #[test]
    fn older_copies_from_before_upgrades_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.db");
        drop(Db::open(&path).unwrap());
        for name in [
            ".bak-v1",
            ".bak-v3",
            ".bak-v5",
            ".bak-v5.partial",
            ".bak-vx",
            ".corrupt-1",
        ] {
            fs::write(sibling(&path, name), b"copy").unwrap();
        }
        drop(Db::open(&path).unwrap());
        let there = |name: &str| sibling(&path, name).exists();
        assert!(!there(".bak-v1") && !there(".bak-v3"));
        assert!(there(".bak-v5"), "the newest stays");
        assert!(there(".bak-v5.partial") && there(".bak-vx") && there(".corrupt-1"));
    }
}
