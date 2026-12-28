//! The music library: folders, scanning, the in-memory index, playlists and artwork.
//!
//! See docs/ARCHITECTURE.md ("라이브러리와 저장"). The SQLite database is the source of
//! truth. [`Library`] keeps every track in memory and publishes immutable
//! [`LibrarySnapshot`]s that the UI reads without locking; all file and database work
//! happens on background threads or in the calling (non-UI) thread.
//!
//! Typical start-up: [`Library::open`], [`Library::set_notifier`], then
//! [`Library::rescan`] and [`Library::start_watching`].
pub mod apple;
mod art;
pub mod backup;
mod check;
mod copies;
pub mod correct;
pub mod cue;
pub mod details;
pub mod duplicates;
mod follow;
#[cfg(test)]
mod hostile;
mod ident;
mod legacy;
mod loudness;
pub mod lyrics;
mod m3u;
pub mod names;
#[cfg(test)]
mod odd_tags;
pub mod online_lyrics;
mod own;
pub mod radio;
pub mod relink;
pub mod remote;
pub mod restore;
mod scan;
mod search;
pub mod smart;
mod snapshot;
pub mod stats;
mod tags;
mod watch;

pub use art::{ArtImage, cover_file};
pub use check::CheckStatus;
pub use ident::{album_key, disc_of, fnv1a64};
pub use loudness::{LoudnessStatus, songs_to_measure};
pub use search::{PreparedQuery, has_hangul, normalize, typed_keys};
pub use snapshot::{Album, Artist, LibrarySnapshot, SortKey};

use crate::model::{Correction, FileText, Track, TrackId};
use crate::storage::db::{Brought, CorrectedAlbum, DB_FILE_NAME, Db, DbError, StoredTrack};
use crate::storage::settings::write_chosen;
use art::ArtCache;
use scan::{Counters, FolderArt, ScanQueue, ScannedFile};
use snapshot::TrackIndex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;
use watch::WatchMsg;

/// How many of the tracks played last are kept in memory (see `Inner::recent_plays`).
const RECENT_PLAYS_KEPT: usize = 1000;
/// How many tracks the history row of their last counted play is remembered for.
const COUNTED_PLAYS_KEPT: usize = 256;

/// Track `from` was taken into `to`: the queue keeps it as `to` (see
/// [`Library::merged_into`]).
///
/// All of them are kept for as long as the app runs, two numbers each and no more of
/// them than rows went: they are asked for long after (the queue once a scan is over,
/// which for a music folder that was moved took thousands of rows into others; the
/// player's host for the places left off, which it read at the start; a play that is
/// counted at the end of a long song). Forgotten at some number, the songs that went
/// first were no longer found, and left the queue.
///
/// Its plays are those of `to` now, so that is where it stands among the songs played
/// last, too: the later of the two places, as the history has it.
fn note_merged(inner: &Inner, from: TrackId, to: TrackId) {
    lock(&inner.merged).insert(from, to);
    let mut recent = lock(&inner.recent_plays);
    if let Some(at) = recent.iter().position(|id| *id == from) {
        match recent.iter().position(|id| *id == to) {
            Some(earlier) if earlier < at => {
                recent.remove(at);
            }
            Some(later) => {
                recent.remove(later);
                recent[at] = to;
            }
            None => recent[at] = to,
        }
    }
}

/// The `kv` key of the record of read CUE sheets (see `Inner::sheets_read`).
const SHEETS_READ_KEY: &str = "cue_sheets_read";

/// What is recorded of a CUE sheet whose tracks were read (see `Inner::sheets_read`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SheetRecord {
    /// The sheet's modification time and size when it was read. (An earlier version
    /// recorded no size: then the time alone tells.)
    mtime: i64,
    #[serde(default)]
    size: Option<u64>,
    /// The numbers of the tracks reading it gave: not every track of a sheet is one
    /// (those that start beyond the end of the audio are not). None: the file was taken
    /// in alone.
    tracks: Vec<u32>,
    /// The audio file's modification time and size then.
    audio_mtime: i64,
    audio_size: u64,
}

impl SheetRecord {
    /// The record of a sheet and its audio file in these states, which gave `tracks`.
    fn new(sheet: scan::Stamp, audio: scan::Stamp, tracks: Vec<u32>) -> Self {
        SheetRecord {
            mtime: sheet.mtime_ns,
            size: Some(sheet.size),
            tracks,
            audio_mtime: audio.mtime_ns,
            audio_size: audio.size,
        }
    }

    /// Whether the record was made of the sheet and its audio file as they are now.
    fn is_of(&self, sheet: scan::Stamp, audio: scan::Stamp) -> bool {
        self.mtime == sheet.mtime_ns
            && self.size.is_none_or(|size| size == sheet.size)
            && self.audio_mtime == audio.mtime_ns
            && self.audio_size == audio.size
    }
}

/// Where the library keeps its files.
#[derive(Debug, Clone)]
pub struct LibraryPaths {
    /// Durable data: `library.db` lives here.
    pub data_dir: PathBuf,
    /// Disposable data: the artwork cache lives in `<cache_dir>/art`.
    pub cache_dir: PathBuf,
}

/// Things that happened while opening the library which the user should be told about.
#[derive(Debug, Clone, Default)]
pub struct OpenReport {
    /// The database was unusable and was moved to this path; a new one was created.
    pub recovered_corrupt_db: Option<PathBuf>,
    /// What took its place is not new but the app's own copy of that moment (Unix
    /// seconds; see `storage::backups`).
    pub restored_from: Option<i64>,
    /// The database was upgraded from this schema version.
    pub migrated_from: Option<u32>,
    /// Albums that have another key than they had (old, new): those that are told
    /// apart by their folder, after the folder got another path. What is kept
    /// elsewhere under an album's key (a pin) follows by this.
    pub album_keys_changed: Vec<(u64, u64)>,
}

/// An album that no song is on any more, and the one its songs are on now (their keys):
/// see [`Library::take_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlbumGone {
    pub before: u64,
    pub now: u64,
    /// It is so because its songs were corrected (`Corrected::album_keys_changed` and
    /// `Library::restore_corrections` tell of it as well, to who asked for that).
    pub corrected: bool,
}

#[derive(Debug)]
pub enum LibraryError {
    /// The folder is already a music folder.
    AlreadyAdded,
    /// The folder lies inside this existing music folder.
    InsideExistingFolder(PathBuf),
    /// The folder contains this existing music folder.
    ContainsExistingFolder(PathBuf),
    NotADirectory,
    InvalidName,
    NotFound,
    Io(std::io::Error),
    Db(String),
}

impl fmt::Display for LibraryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LibraryError::AlreadyAdded => write!(f, "the folder is already in the library"),
            LibraryError::InsideExistingFolder(root) => write!(
                f,
                "the folder is inside a folder that is already in the library ({})",
                root.display()
            ),
            LibraryError::ContainsExistingFolder(root) => write!(
                f,
                "the folder contains a folder that is already in the library ({})",
                root.display()
            ),
            LibraryError::NotADirectory => write!(f, "not a folder"),
            LibraryError::InvalidName => write!(f, "the name must not be empty"),
            LibraryError::NotFound => write!(f, "not found"),
            LibraryError::Io(err) => write!(f, "file error: {err}"),
            LibraryError::Db(message) => write!(f, "library database error: {message}"),
        }
    }
}

impl std::error::Error for LibraryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LibraryError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LibraryError {
    fn from(err: std::io::Error) -> Self {
        LibraryError::Io(err)
    }
}

impl From<rusqlite::Error> for LibraryError {
    fn from(err: rusqlite::Error) -> Self {
        LibraryError::Db(err.to_string())
    }
}

impl From<DbError> for LibraryError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::Io(err) => LibraryError::Io(err),
            other => LibraryError::Db(other.to_string()),
        }
    }
}

/// A music folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub id: i64,
    pub path: PathBuf,
    /// False while the folder does not exist (e.g. its drive is unplugged).
    pub online: bool,
    pub track_count: usize,
    /// Unix seconds of the last completed full scan.
    pub last_scan_at: Option<i64>,
}

/// Progress of background scanning. Counters cover the current scan session (from the
/// first request until the scanner is idle again) and keep their final values afterwards.
#[derive(Clone, Debug, Default)]
pub struct ScanStatus {
    pub running: bool,
    /// Audio files seen by the directory walk.
    pub files_found: u64,
    /// Files dealt with (unchanged, read, unsupported or failed).
    pub files_done: u64,
    pub tracks_added: u64,
    pub tracks_updated: u64,
    /// Files in a known container that the player cannot play (DRM, Opus, …).
    pub unsupported: u64,
    /// Files that could not be read or parsed.
    pub errors: u64,
    pub current_root: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistInfo {
    pub id: i64,
    pub name: String,
    pub item_count: usize,
}

/// One entry of a playlist. `item_id` identifies the entry itself, so the same track can
/// appear several times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaylistItem {
    pub item_id: i64,
    pub track_id: TrackId,
}

/// A playlist of another record (see `Library::take_over`), as it is to be made here.
struct ListIn<'a> {
    name: String,
    /// Its songs that are in the library or may be, in its order.
    places: Vec<Place<'a>>,
    /// It had no songs in the record either: it is made all the same, empty.
    empty_there: bool,
}

/// A song of such a playlist.
#[derive(Clone, Copy)]
enum Place<'a> {
    Song(TrackId),
    /// One of these, and which cannot be told: the list is made without it, and is
    /// known by it.
    OneOf(&'a HashSet<TrackId>),
}

impl ListIn<'_> {
    /// The songs the list is made with.
    fn tracks(&self) -> Vec<TrackId> {
        self.places
            .iter()
            .filter_map(|place| match place {
                Place::Song(id) => Some(*id),
                Place::OneOf(_) => None,
            })
            .collect()
    }

    /// Whether a list of `items` is this one: the same songs in the same order, each
    /// that cannot be told from others there as one of them, or not there at all (as
    /// when this list came in before).
    fn is(&self, items: &[TrackId]) -> bool {
        let mut items = items.iter().peekable();
        self.places.iter().all(|place| match place {
            Place::Song(id) => items.next() == Some(id),
            Place::OneOf(songs) => {
                items.next_if(|item| songs.contains(item));
                true
            }
        }) && items.next().is_none()
    }
}

/// What [`Library::take_over`] did.
#[derive(Debug, Clone, Default)]
struct TakenIn {
    /// Playlists made.
    playlists: usize,
    /// Songs whose details were corrected by it.
    corrected: usize,
    /// Places left off that were taken.
    places: usize,
    /// As `Corrected::album_keys_changed`.
    album_keys_changed: Vec<(u64, u64)>,
}

/// What an Apple Music library import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppleImport {
    /// Songs of the export found in the library (by their file).
    pub matched: usize,
    /// Songs of the export whose file is not in the library.
    pub unmatched: usize,
    /// Playlists made.
    pub playlists: usize,
}

/// Result of importing an M3U playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M3uImport {
    pub playlist_id: i64,
    pub name: String,
    /// Number of entries added to the playlist.
    pub matched: usize,
    /// Entries (as written in the file) that could not be found or read.
    pub missing: Vec<String>,
    /// The file named more songs than are read from one playlist: reading stopped
    /// after this many entries, and what follows them is not in the list (and not
    /// among `missing`: it was never looked for).
    pub stopped_at: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlaylistData {
    id: i64,
    name: String,
    items: Vec<PlaylistItem>,
}

pub(crate) struct Entry {
    pub(crate) track: Arc<Track>,
    pub(crate) index: Arc<TrackIndex>,
    /// The track's artwork is an image file in its folder (not embedded in the file).
    pub(crate) folder_art: bool,
    /// What the file says of what the listener corrected (see `model::Correction`),
    /// while `track` holds a correction: `track` with these is the track as its file
    /// has it.
    pub(crate) file: Option<Arc<FileText>>,
}

impl Entry {
    /// The track as its file has it: what the listener corrected left out.
    pub(crate) fn as_file(&self) -> Arc<Track> {
        match &self.file {
            None => Arc::clone(&self.track),
            Some(file) => {
                let mut track = (*self.track).clone();
                file.put_back(&mut track);
                Arc::new(track)
            }
        }
    }
}

pub(crate) struct RootState {
    pub(crate) id: i64,
    /// The folder as the user added it; track paths start with this.
    pub(crate) path: PathBuf,
    /// `path` with symbolic links resolved and in its on-disk spelling (equal to `path`
    /// while the folder is offline and cannot be resolved).
    pub(crate) canonical: PathBuf,
    pub(crate) online: bool,
    pub(crate) last_scan_at: Option<i64>,
    /// Set while the folder's path exists but its known files were not found there:
    /// the highest track id from before that was noticed. Until a track up to that id
    /// is seen again, missing tracks of the folder are kept, not removed.
    pub(crate) unconfirmed_after: Option<TrackId>,
}

/// A symbolic link to a directory that a scan followed inside a music folder.
///
/// Kept from run to run (the `kv` table, see [`Inner::save_links`]): the songs behind
/// a link are in the library under the link's path from one run to the next, and a
/// file opened where the link leads has to be known as one of them before the
/// folder's first scan of a run has been through, too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FollowedLink {
    pub(crate) root_id: i64,
    /// Path of the link itself, in library spelling.
    pub(crate) link: PathBuf,
    /// Resolved directory the link points to.
    pub(crate) target: PathBuf,
    /// What the link itself said when it was followed (as `fs::read_link` gives it):
    /// a link that says something else now is another link.
    pub(crate) text: PathBuf,
}

impl FollowedLink {
    /// Whether what is at the link's path is still that link: a link (not a folder
    /// or a file in its place, not nothing) that says what it said. Asks only about
    /// the link itself, not about where it leads.
    pub(crate) fn is_still_that_link(&self) -> bool {
        fs::symlink_metadata(&self.link).is_ok_and(|meta| meta.file_type().is_symlink())
            && fs::read_link(&self.link).is_ok_and(|text| text == self.text)
    }

    /// Whether the link, still the one that was followed, leads nowhere at the
    /// moment: the drive it leads to is away. It is a followed link all the same, as
    /// the songs behind it are still the library's (kept as unavailable). `false`
    /// also when that cannot be told (it may not be looked at just now).
    pub(crate) fn leads_nowhere_now(&self) -> bool {
        self.is_still_that_link()
            && fs::metadata(&self.link).is_err_and(|err| {
                matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                )
            })
    }
}

/// The `kv` key under which the followed links are kept (see [`FollowedLink`]).
const FOLLOWED_LINKS_KEY: &str = "followed_links";

/// A followed link as it is kept: its paths as text. (A link with a path that is no
/// text is not kept, and is known from the scans of the run alone, as all were.)
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct LinkRecord {
    root: i64,
    link: String,
    target: String,
    text: String,
}

impl LinkRecord {
    fn of(link: &FollowedLink) -> Option<Self> {
        Some(LinkRecord {
            root: link.root_id,
            link: link.link.to_str()?.to_string(),
            target: link.target.to_str()?.to_string(),
            text: link.text.to_str()?.to_string(),
        })
    }

    fn into_link(self) -> FollowedLink {
        FollowedLink {
            root_id: self.root,
            link: PathBuf::from(self.link),
            target: PathBuf::from(self.target),
            text: PathBuf::from(self.text),
        }
    }
}

/// The followed links as they are written to the `kv` table: in one order, so that
/// the same links are the same text.
fn links_as_kept(links: &[FollowedLink]) -> Option<String> {
    let mut records: Vec<LinkRecord> = links.iter().filter_map(LinkRecord::of).collect();
    records.sort();
    records.dedup();
    serde_json::to_string(&records).ok()
}

/// The tracks whose files are still to be read again for the rules tags are read by
/// (see `scan::TEXT_RULES`), as the library is opened: those an earlier run left on its
/// list, and, when the library's files were last read by other rules than today's (or
/// nothing says by which), every track. Then the list is written, and after it the word
/// that the library is read by these rules: a list that cannot be written is made again
/// by the next run.
///
/// A list that cannot be read is no list: nothing tells which songs were still to be
/// read, so all are, once more.
fn text_owed_at_open(db: &Db, state: &State) -> HashSet<TrackId> {
    let listed: Option<Vec<TrackId>> = match db.kv_get(scan::TEXT_OWED_KEY) {
        Ok(Some(list)) => serde_json::from_str(&list).ok(),
        Ok(None) => Some(Vec::new()),
        Err(_) => None,
    };
    let by_these_rules = matches!(
        db.kv_get(scan::TEXT_RULES_KEY),
        Ok(Some(rules)) if rules == scan::TEXT_RULES
    );
    let mut owed: HashSet<TrackId> = listed
        .iter()
        .flatten()
        .copied()
        .filter(|id| state.tracks.contains_key(id))
        .collect();
    if by_these_rules && listed.is_some() {
        return owed;
    }
    owed.extend(
        state
            .tracks
            .keys()
            .copied()
            .filter(|id| !Library::is_remote(*id)),
    );
    let mut list: Vec<TrackId> = owed.iter().copied().collect();
    list.sort_unstable();
    let written = serde_json::to_string(&list)
        .map_err(|err| err.to_string())
        .and_then(|list| {
            db.kv_set(scan::TEXT_OWED_KEY, &list)
                .map_err(|err| err.to_string())
        })
        .and_then(|()| {
            db.kv_set(scan::TEXT_RULES_KEY, scan::TEXT_RULES)
                .map_err(|err| err.to_string())
        });
    match written {
        Ok(()) if !owed.is_empty() => tracing::info!(
            tracks = owed.len(),
            "tags are read by new rules: these songs are read again"
        ),
        Ok(()) => {}
        Err(err) => tracing::warn!(%err, "could not record which songs are to be read again"),
    }
    owed
}

/// The followed links kept by an earlier run (`kept`: the `kv` value, if there is
/// one), as far as they can be trusted now. Nothing of a record that cannot be read.
/// Of the others, a link counts only if it lies in a music folder of the library,
/// and, where that folder is there to be asked, if it is still the link that was
/// followed: what was a link when the app closed may be a folder now, or lead
/// elsewhere, and paths mapped by it would be wrong ones. Where it leads is not
/// asked here (the library is being opened, and a place on a share that is gone
/// would keep it waiting): the scans do, see `scan::remember_links`.
fn links_kept(kept: Option<&str>, roots: &[RootState]) -> Vec<FollowedLink> {
    let Some(kept) = kept else {
        return Vec::new();
    };
    let records: Vec<LinkRecord> = match serde_json::from_str(kept) {
        Ok(records) => records,
        Err(err) => {
            tracing::warn!(%err, "the record of followed links cannot be read; the scans make it anew");
            return Vec::new();
        }
    };
    records
        .into_iter()
        .map(LinkRecord::into_link)
        .filter(|link| {
            let Some(root) = roots.iter().find(|root| root.id == link.root_id) else {
                return false;
            };
            link.link != root.path
                && link.link.starts_with(&root.path)
                && link.target.is_absolute()
                && (!root.online || link.is_still_that_link())
        })
        .collect()
}

/// In-memory mirror of the `roots` and `tracks` tables.
#[derive(Default)]
pub(crate) struct State {
    pub(crate) tracks: HashMap<TrackId, Entry>,
    by_path: HashMap<PathBuf, TrackId>,
    pub(crate) roots: Vec<RootState>,
    /// Directory links followed by scans (those of earlier runs too, see
    /// [`FollowedLink`]); lets a resolved path be mapped back to the spelling under
    /// which the scanner stored the file.
    pub(crate) links: Vec<FollowedLink>,
    /// Bumped by every change to `tracks`; lets `publish` skip redundant rebuilds.
    revision: u64,
    /// Bumped whenever tracks leave the library (see [`Library::removals`]).
    removals: u64,
    /// What the listener corrected of songs (see `model::Correction`), with each
    /// song's compilation flag (what the album a correction puts it on is told by):
    /// laid over what the files say wherever a track comes in (`insert`).
    corrections: HashMap<TrackId, (Correction, bool)>,
    /// The songs that a scan found on another album than the one they were on (the
    /// albums' keys, before and after), since the scan before (see `albums_gone`).
    moved_albums: Vec<(u64, u64)>,
    /// The albums that are gone because their songs were corrected, each with the one
    /// it is now, until the songs are published as corrected.
    corrected_albums: Vec<(u64, u64)>,
}

impl State {
    /// A song that was on the album `before` is on the album `now` by what a scan found.
    pub(crate) fn album_moved(&mut self, before: u64, now: u64) {
        if before != now {
            self.moved_albums.push((before, now));
        }
    }

    /// The albums that no song is on any more because a scan found all of them on other
    /// albums, or because they were corrected, each with the one it is now. (An album's
    /// songs are taken in over several batches: it is told once the last one went.)
    fn albums_gone(&mut self) -> Vec<AlbumGone> {
        let found = correct::albums_followed(self, self.moved_albums.clone());
        self.moved_albums
            .retain(|(before, _)| !found.iter().any(|(old, _)| old == before));
        let told = |corrected| {
            move |(before, now)| AlbumGone {
                before,
                now,
                corrected,
            }
        };
        let corrected = std::mem::take(&mut self.corrected_albums);
        (found.into_iter().map(told(false)))
            .chain(corrected.into_iter().map(told(true)))
            .collect()
    }

    pub(crate) fn root(&self, id: i64) -> Option<&RootState> {
        self.roots.iter().find(|root| root.id == id)
    }

    pub(crate) fn root_mut(&mut self, id: i64) -> Option<&mut RootState> {
        self.roots.iter_mut().find(|root| root.id == id)
    }

    /// The music folder that contains `path`, if any.
    pub(crate) fn root_containing(&self, path: &Path) -> Option<&RootState> {
        self.roots.iter().find(|root| path.starts_with(&root.path))
    }

    pub(crate) fn id_of_path(&self, path: &Path) -> Option<TrackId> {
        self.by_path.get(path).copied()
    }

    /// Maps a resolved (canonical) file path to the spelling the library uses for it and
    /// the music folder it belongs to: a file under a music folder is spelled through
    /// that folder's path as the user added it, and a file reached by a scan through a
    /// directory link is spelled through that link. Other paths are returned unchanged.
    pub(crate) fn library_path(&self, canonical: &Path) -> (PathBuf, Option<i64>) {
        for root in &self.roots {
            if let Ok(relative) = canonical.strip_prefix(&root.canonical) {
                return (root.path.join(relative), Some(root.id));
            }
            if canonical.starts_with(&root.path) {
                return (canonical.to_path_buf(), Some(root.id));
            }
        }
        // The most specific link wins when links are nested.
        let link = self
            .links
            .iter()
            .filter(|link| canonical.starts_with(&link.target))
            .max_by_key(|link| link.target.as_os_str().len());
        if let Some(link) = link
            && let Ok(relative) = canonical.strip_prefix(&link.target)
        {
            return (link.link.join(relative), Some(link.root_id));
        }
        (canonical.to_path_buf(), None)
    }

    /// Adds a track as a row of the database has it: what the listener corrected of
    /// it is as the row says (where the row was read from the database: see
    /// `StoredTrack::correction`), and laid over what its file says.
    ///
    /// (A song that is on another album by it, its file's tags or folder being others
    /// now, takes along what is kept elsewhere under the album's key: `albums_gone`.)
    pub(crate) fn insert_stored(&mut self, row: StoredTrack) -> Arc<Track> {
        let id = row.track.id;
        match row.correction {
            Some(correction) if !correction.is_empty() => {
                self.corrections.insert(id, (correction, row.compilation));
            }
            Some(_) => {
                self.corrections.remove(&id);
            }
            None => {
                if let Some((_, compilation)) = self.corrections.get_mut(&id) {
                    *compilation = row.compilation;
                }
            }
        }
        let before = self.tracks.get(&id).map(|entry| entry.track.album_key);
        let track = self.insert(row.track, row.art_from_folder);
        if let Some(before) = before {
            self.album_moved(before, track.album_key);
        }
        track
    }

    /// What the listener corrected of a song, if anything.
    pub(crate) fn correction(&self, id: TrackId) -> Option<&Correction> {
        self.corrections.get(&id).map(|(correction, _)| correction)
    }

    /// Sets what the listener corrected of a song in the library (`None` or an empty
    /// one: nothing), and lays it over what its file says. `compilation`: the
    /// file's compilation flag, where the database tells it (else the one known
    /// stays).
    pub(crate) fn set_correction(
        &mut self,
        id: TrackId,
        correction: Option<Correction>,
        compilation: Option<bool>,
    ) -> Option<Arc<Track>> {
        let entry = self.tracks.get(&id)?;
        let (file, folder_art) = ((*entry.as_file()).clone(), entry.folder_art);
        let known = self.corrections.get(&id).map(|(_, flag)| *flag);
        match correction.filter(|c| !c.is_empty()) {
            Some(correction) => {
                let flag = compilation.or(known).unwrap_or(false);
                self.corrections.insert(id, (correction, flag));
            }
            None => {
                self.corrections.remove(&id);
            }
        }
        Some(self.insert(file, folder_art))
    }

    /// Adds a track or replaces the one with the same id. `track` is as its file has
    /// it: what the listener corrected of it is laid over it here.
    pub(crate) fn insert(&mut self, track: Track, folder_art: bool) -> Arc<Track> {
        let (track, file) = self.corrected(track);
        let reused_index = match self.tracks.get(&track.id) {
            Some(old) => {
                if old.track.path != track.path {
                    self.by_path.remove(&old.track.path);
                }
                // (Everything the index is made from: see `TrackIndex::new`.)
                let same_text = old.track.title == track.title
                    && old.track.artist == track.artist
                    && old.track.album == track.album
                    && old.track.album_artist == track.album_artist
                    && old.track.genre == track.genre
                    && old.track.credits == track.credits;
                // (The disc: what the tag says, or the folder the file lies in.)
                let same_disc = old.track.disc_no == track.disc_no && old.track.path == track.path;
                (same_text && same_disc).then(|| Arc::clone(&old.index))
            }
            None => None,
        };
        let index = reused_index.unwrap_or_else(|| Arc::new(TrackIndex::new(&track)));
        self.by_path.insert(track.path.clone(), track.id);
        let track = Arc::new(track);
        self.tracks.insert(
            track.id,
            Entry {
                track: Arc::clone(&track),
                index,
                folder_art,
                file,
            },
        );
        self.revision += 1;
        track
    }

    /// `track` (as its file has it) with what the listener corrected of it, and what
    /// the file says of that. What the file says already is no correction any more:
    /// it is let go (and the database lets it go when the file is scanned, see
    /// `Db::upsert_tracks`).
    fn corrected(&mut self, mut track: Track) -> (Track, Option<Arc<FileText>>) {
        let Some((correction, compilation)) = self.corrections.get(&track.id) else {
            return (track, None);
        };
        let file = FileText::of(&track);
        let left = correction.beyond(&file);
        let compilation = *compilation;
        if left.is_empty() {
            self.corrections.remove(&track.id);
            return (track, None);
        }
        if left != *correction {
            self.corrections
                .insert(track.id, (left.clone(), compilation));
        }
        left.lay_over(&mut track, compilation);
        (track, Some(Arc::new(file)))
    }

    pub(crate) fn remove(&mut self, id: TrackId) -> Option<Arc<Track>> {
        let entry = self.tracks.remove(&id)?;
        self.corrections.remove(&id);
        if self.by_path.get(&entry.track.path) == Some(&id) {
            self.by_path.remove(&entry.track.path);
        }
        self.revision += 1;
        self.removals += 1;
        Some(entry.track)
    }

    /// Changes fields that are not part of the search index or of a track's identity
    /// (availability, folder, favourite, play statistics).
    pub(crate) fn update(
        &mut self,
        id: TrackId,
        change: impl FnOnce(&mut Track),
    ) -> Option<Arc<Track>> {
        let entry = self.tracks.get_mut(&id)?;
        let mut track = (*entry.track).clone();
        change(&mut track);
        entry.track = Arc::new(track);
        self.revision += 1;
        Some(Arc::clone(&entry.track))
    }

    /// Sets a track's artwork and where it comes from.
    pub(crate) fn set_art(&mut self, id: TrackId, art_id: Option<String>, folder_art: bool) {
        if let Some(entry) = self.tracks.get_mut(&id) {
            entry.folder_art = folder_art;
        }
        self.update(id, |t| t.art_id = art_id);
    }
}

/// Artwork cache files waiting to be regenerated.
#[derive(Default)]
struct ArtJobs {
    /// Requested ids, oldest first. The newest request is served first: it is what the
    /// user is looking at now.
    pending: std::collections::VecDeque<String>,
    /// Ids in `pending` or being worked on.
    active: HashSet<String>,
    /// Ids that could not be regenerated; not retried until the next scan finishes.
    failed: HashSet<String>,
}

/// Upper bound of queued artwork regenerations; older requests are dropped beyond it.
const ART_QUEUE_LIMIT: usize = 64;

/// How long quitting waits for the library's threads together.
const SHUTDOWN_PATIENCE: std::time::Duration = std::time::Duration::from_secs(3);

type Notifier = Arc<dyn Fn() + Send + Sync>;
/// See `Inner::step_in`.
#[cfg(test)]
type StepIn = Box<dyn FnOnce() + Send>;

pub(crate) struct Inner {
    /// Where the database lies.
    db_path: PathBuf,
    db: Mutex<Db>,
    state: Mutex<State>,
    snapshot: RwLock<Arc<LibrarySnapshot>>,
    /// Serialises snapshot replacement; holds the state revision of the last full build.
    publish_lock: Mutex<Option<u64>>,
    generation: AtomicU64,
    playlists: Mutex<Vec<PlaylistData>>,
    playlists_generation: AtomicU64,
    notifier: RwLock<Option<Notifier>>,
    /// Tracks of media servers on the network that the play queue names.
    remote: Mutex<remote::Catalog>,
    remote_generation: AtomicU64,
    art: ArtCache,
    art_jobs: Mutex<ArtJobs>,
    art_wake: Condvar,
    /// Bumped whenever a regenerated cover becomes available.
    art_generation: AtomicU64,
    scan: ScanQueue,
    counters: Counters,
    /// The run that measures the loudness of untagged tracks.
    loudness: loudness::LoudnessJob,
    /// The run that checks files (integrity, dynamic range, true peak).
    checks: check::CheckJob,
    /// Files that could not be added, by path, with the size and mtime they had. Lets
    /// later scans count them again without reading them again (not persisted).
    skipped: Mutex<HashMap<PathBuf, scan::Skipped>>,
    /// Tracks that scans added recently, with the time they were added. A file that was
    /// moved shows up as "new" and as "missing" in two different scans when it changes
    /// music folder or when the watcher reports the move in two parts; this lets the
    /// later scan still connect the two.
    recently_added: Mutex<std::collections::VecDeque<(TrackId, std::time::Instant)>>,
    /// The tracks played last, most recent first, each once (at most
    /// `RECENT_PLAYS_KEPT`): the window asks for them in a frame, which must not wait
    /// for the database. Read from the history when the library is opened and kept up
    /// by `record_play` and by `note_merged`; a track that has left the library since is
    /// passed over.
    recent_plays: Mutex<Vec<TrackId>>,
    /// The history row of the play counted last for a track in this run, where how
    /// long it was listened to is written ([`Library::record_listened`]).
    counted_plays: Mutex<HashMap<TrackId, i64>>,
    /// Tracks taken into others in this run (a file found moved; the same file as
    /// another track): the queue keeps them as the one they went into.
    pub(crate) merged: Mutex<HashMap<TrackId, TrackId>>,
    /// Places left off in songs that came in with another record, for the player's
    /// host, which keeps the places itself (see [`Library::take_places_brought`]).
    places_brought: Mutex<Vec<crate::storage::db::PlaceRow>>,
    /// Files whose songs the user removed from the library while the files stayed on
    /// disk (a CUE sheet's track under its track path). A scan passes them by: without
    /// this a removed song was back as a new one when its folder was scanned again,
    /// which is at every start. A file leaves the list when it is opened by hand, when
    /// it is gone from the disk, or when its folder is no music folder any more. Kept
    /// in the database (`removed_files`).
    removed: Mutex<HashSet<PathBuf>>,
    /// CUE sheets whose tracks are in the library, by `scan::sheet_key`, with what was
    /// recorded when they were read: a sheet changed since (or missing a track it gave)
    /// is read again. Kept in the `kv` table (see [`Inner::save_sheet_records`]).
    sheets_read: Mutex<HashMap<String, SheetRecord>>,
    /// `sheets_read` changed since it was last saved.
    sheets_dirty: AtomicBool,
    /// The followed links as they were last written to (or read from) the `kv`
    /// table: they are written again only when they have changed.
    links_saved: Mutex<Option<String>>,
    /// Tracks an earlier version read by other rules, still to be read again though their files have not changed (see `scan::TEXT_RULES`). A track
    /// leaves the list when a reading of its file is in the library. Kept in the `kv`
    /// table (see [`Inner::save_text_owed`]). Never held while another lock is asked
    /// for.
    text_owed: Mutex<HashSet<TrackId>>,
    /// `text_owed` changed since it was last saved.
    text_owed_dirty: AtomicBool,
    /// There may be files without a print of their sound (see `scan::fill_prints`):
    /// when the library is opened, and whenever files came, changed or are there
    /// again (`commit_scanned`, `revive`), whoever wrote them. The scan thread takes
    /// the mark when it next has nothing else to do.
    prints_due: AtomicBool,
    /// Albums that are others now, for the app to follow (see
    /// `Library::take_snapshot`). Locked after `snapshot`, so that what is told goes
    /// with the snapshot in which it is so.
    albums_gone: Mutex<Vec<AlbumGone>>,
    /// Makes the next folder scan panic (tests of the scan thread's containment).
    #[cfg(test)]
    panic_in_next_scan: AtomicBool,
    /// What a test has done at a place in the code, once, by the place's name (see
    /// [`Inner::step_in`]).
    #[cfg(test)]
    steps_in: Mutex<HashMap<&'static str, StepIn>>,
    /// Directories a scan takes for ones that cannot be read (tests only, see
    /// [`Library::debug_fail_reading`]); empty in the app.
    fail_reading: Mutex<HashSet<PathBuf>>,
    /// Minimum time between snapshot rebuilds during a scan, in milliseconds.
    publish_interval_ms: AtomicU64,
    tag_reads: AtomicU64,
    shutdown: AtomicBool,
    watch_tx: Mutex<Option<Sender<WatchMsg>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// Files that were read could not be written to the library (see
/// `Inner::try_commit_scanned`).
#[derive(Debug)]
pub(crate) struct NotStored;

/// Lock order: `db` before `state`, `playlists` and `removed`; `publish_lock` before
/// `state`. The notifier is never called with a lock held. Tracks in `state` are only
/// changed while `db` is held, so holding `db` alone is enough to read a stable view;
/// `state` itself is only ever held for short in-memory work (never across database or
/// file access), which keeps `Library::track` and `Library::roots` fast at all times.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Whether `known` is `name` as a list that came in is named here: the name itself,
/// or the name with the mark it gets where the name is taken (see
/// `Library::take_over`): `mark` a number, "Drive (2)", "Drive (3)"; `mark` a word,
/// "Drive (Apple Music)", "Drive (Apple Music 2)". Nothing else in brackets: those
/// are names the listener gave.
fn is_marked_name(known: &str, name: &str, mark: &str) -> bool {
    if known == name {
        return true;
    }
    let Some(inside) = known
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix(" ("))
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    // A count as the app writes it: 2 and on, no leading zero.
    let counted =
        |text: &str| !text.starts_with('0') && text.parse::<u32>().is_ok_and(|number| number >= 2);
    if mark.parse::<u32>().is_ok() {
        counted(inside)
    } else {
        inside == mark
            || inside
                .strip_prefix(mark)
                .and_then(|rest| rest.strip_prefix(' '))
                .is_some_and(counted)
    }
}

/// `path` with symbolic links resolved and in its on-disk spelling; `path` itself if it
/// cannot be resolved (e.g. the folder is offline).
pub(crate) fn resolve_dir(path: &Path) -> PathBuf {
    resolved(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path` as the system resolves it: symbolic links followed, and (on a Mac and on
/// Windows) in the disk's own spelling. The path of a file that is there.
///
/// Windows answers in its "verbatim" form, `\\?\C:\Music\a.flac`. That is another
/// text for `C:\Music\a.flac`, the form paths have everywhere else in the app (as
/// they are picked, dropped, met by a scan, written into playlists): compared with
/// those, or kept in the library, a verbatim path would be a second path for the same
/// file. So the plain form is given wherever there is one (see [`plain_text`]).
pub(crate) fn resolved(path: &Path) -> std::io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    Ok(plain_path(&real).unwrap_or(real))
}

/// The plain form of a path that is in Windows' verbatim form and has one.
fn plain_path(path: &Path) -> Option<PathBuf> {
    path.to_str().and_then(plain_text).map(PathBuf::from)
}

/// The plain form of a Windows path given in the verbatim form, as text: a drive's
/// `\\?\C:\Music\a.flac` is `C:\Music\a.flac`, a share's `\\?\UNC\nas\music\a.flac` is
/// `\\nas\music\a.flac`. `None` for a path that is not in that form (any path of
/// another system, which begins otherwise), and for one that only the verbatim form
/// can name: in a plain path Windows takes dots and spaces off the end of a name,
/// reads `.` and `..` as steps and `/` as a separator, and takes some names for
/// devices (`NUL`, `COM1`, also `nul.flac`), none of which it does in a verbatim one.
/// The length does not matter: files below the 260 characters' limit and beyond it are
/// opened alike by their plain paths (the standard library sees to that).
fn plain_text(verbatim: &str) -> Option<String> {
    /// Names Windows takes for devices in a plain path, whatever follows a dot.
    const DEVICES: [&str; 30] = [
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM0",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "COM\u{b9}",
        "COM\u{b2}",
        "COM\u{b3}",
        "LPT0",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "LPT\u{b9}",
        "LPT\u{b2}",
        "LPT\u{b3}",
    ];
    let rest = verbatim.strip_prefix(r"\\?\")?;
    // The plain path, and its names: the folders and the file, for a share also the
    // server and the share.
    let (plain, names) = match rest.strip_prefix(r"UNC\") {
        Some(share) => ((!share.is_empty()).then(|| format!(r"\\{share}"))?, share),
        None => {
            let mut letters = rest.chars();
            let on_a_drive = letters.next().is_some_and(|c| c.is_ascii_alphabetic())
                && letters.as_str().starts_with(r":\");
            // (Other verbatim paths, of a volume by its id or of a device, have no
            // plain form.)
            (on_a_drive.then(|| rest.to_string())?, &rest[3..])
        }
    };
    let means_the_same = |name: &str| {
        let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
        // (`.` and `..` end with a dot.)
        !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name.contains('/')
            && !DEVICES
                .iter()
                .any(|device| stem.eq_ignore_ascii_case(device))
    };
    // (A separator at the end, as after a drive's letter, ends no name.)
    let names = names.strip_suffix('\\').unwrap_or(names);
    (names.is_empty() || names.split('\\').all(means_the_same)).then_some(plain)
}

/// The keys of the albums that songs are shown on by a correction (see
/// `model::Correction`), by song: they are made as the song comes into memory, and are
/// not in the database.
fn corrected_album_keys(db: &Db) -> rusqlite::Result<HashMap<TrackId, u64>> {
    let tracks = db.tracks_on_corrected_albums()?;
    let key = |(id, path, album, album_artist, compilation): &CorrectedAlbum| {
        (*id, album_key(album, album_artist, *compilation, path))
    };
    Ok(tracks.iter().map(key).collect())
}

/// Gives every track that names no album artist the album key of the path it has now
/// (see `ident::album_key`), and tells which keys became which. `corrected`: the
/// [`corrected_album_keys`] from before the paths changed; those that are others now
/// are told as well.
fn rekey_albums(
    db: &mut Db,
    corrected: &HashMap<TrackId, u64>,
) -> rusqlite::Result<Vec<(u64, u64)>> {
    let mut changed: Vec<(TrackId, u64)> = Vec::new();
    let mut keys: Vec<(u64, u64)> = Vec::new();
    for (id, path, album, compilation, before) in db.tracks_without_album_artist()? {
        let now = album_key(&album, "", compilation, &path);
        if now != before {
            changed.push((id, now));
            keys.push((before, now));
        }
    }
    if !changed.is_empty() {
        db.set_album_keys(&changed)?;
    }
    if !corrected.is_empty() {
        for (id, now) in corrected_album_keys(db)? {
            if let Some(&before) = corrected.get(&id)
                && before != now
            {
                keys.push((before, now));
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

/// How long the music folders are given, all together, to say whether they are there
/// when the library is opened. A disk answers in no time, one that was asleep in a
/// few seconds.
const FOLDERS_ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Asks `ask` about each of `paths`, all at the same time and on threads of their own,
/// and gives the answers that came within `wait` (`None` for the others).
///
/// The library is opened before there is a window. A music folder on a share whose
/// server is gone (the laptop on another network, the NAS switched off) answers a
/// question about it after a minute or more, or never: asked one after the other on
/// the thread that opens the window, such a folder kept the app from appearing at
/// all. A folder that does not answer in time is treated as one that is not there;
/// the scan that follows the opening looks again, on its own thread.
fn asked_together<T: Send + 'static>(
    paths: &[PathBuf],
    wait: Duration,
    ask: impl Fn(&Path) -> T + Send + Sync + 'static,
) -> Vec<Option<T>> {
    let ask = Arc::new(ask);
    let (answered, answers) = std::sync::mpsc::channel();
    for (at, path) in paths.iter().enumerate() {
        let (asking, telling, asked) = (Arc::clone(&ask), answered.clone(), path.clone());
        let on_its_own = std::thread::Builder::new()
            .name("oneum-folder-probe".into())
            .spawn(move || {
                let _ = telling.send((at, asking(&asked)));
            });
        if on_its_own.is_err() {
            // (No thread to be had: asked here, as it always was.)
            let _ = answered.send((at, ask(path)));
        }
    }
    drop(answered);
    let until = std::time::Instant::now() + wait;
    let mut given: Vec<Option<T>> = paths.iter().map(|_| None).collect();
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        match answers.recv_timeout(left) {
            Ok((at, answer)) => given[at] = Some(answer),
            // Everyone has answered, or the time is over.
            Err(_) => break,
        }
    }
    given
}

/// Reads a playlist file, refusing files that are implausibly large (and what is not a
/// regular file: a pipe would never deliver).
fn read_playlist_file(path: &Path) -> Result<Vec<u8>, LibraryError> {
    crate::storage::files::read_bounded(path, m3u::MAX_FILE_BYTES)?.ok_or_else(|| {
        LibraryError::Io(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            "the file is too large to be a playlist, or not a regular file",
        ))
    })
}

/// A CUE sheet in a folder, as far as it says which file there is its audio file.
struct FolderSheet {
    path: PathBuf,
    file: SheetFile,
    /// The numbers of its tracks.
    numbers: Vec<u32>,
}

/// The audio file of a sheet in a folder.
enum SheetFile {
    /// The file the sheet names.
    Named(PathBuf),
    /// The sheet cannot be read just now: the file of this size, by the record of the
    /// sheet's last reading (as the scan knows it meanwhile, see `scan::hold_sheet`).
    OfSize(u64),
}

/// The CUE sheets in `folder` that are for one audio file there, in the order of their
/// names (the first one for a file has it, as for the scan).
fn sheets_in(inner: &Inner, folder: &Path) -> Vec<FolderSheet> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut sheets: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
        })
        .collect();
    sheets.sort();
    let mut found: Vec<FolderSheet> = Vec::new();
    for path in sheets {
        let named = cue::read_checked(&path).and_then(|sheet| match sheet {
            Some(sheet) => Ok(cue::audio_of_checked(&path, &sheet)?.map(|audio| {
                let numbers = sheet.tracks.iter().map(|t| t.number).collect();
                (SheetFile::Named(audio), numbers)
            })),
            None => Ok(None),
        });
        let sheet = match named {
            Ok(sheet) => sheet,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            // It (or its file) cannot be examined just now: what its last reading
            // recorded stands for it.
            Err(_) => lock(&inner.sheets_read)
                .get(&scan::sheet_key(&path))
                .map(|record| (SheetFile::OfSize(record.audio_size), record.tracks.clone())),
        };
        if let Some((file, numbers)) = sheet {
            found.push(FolderSheet {
                path,
                file,
                numbers,
            });
        }
    }
    found
}

fn to_stored(file: ScannedFile, now: i64) -> StoredTrack {
    let root_id = file.root_id;
    let tags = file.tags;
    let album_key = album_key(
        &tags.album,
        &tags.album_artist,
        tags.compilation,
        &file.path,
    );
    StoredTrack {
        track: Track {
            id: 0,
            path: file.path,
            root_id,
            available: true,
            title: tags.title,
            artist: tags.artist,
            album_artist: tags.album_artist,
            album: tags.album,
            album_key,
            disc_no: tags.disc_no,
            track_no: tags.track_no,
            year: tags.year,
            genre: tags.genre,
            credits: tags.credits.kept(),
            duration_ms: tags.duration_ms,
            codec: tags.codec.to_string(),
            container: tags.container.to_string(),
            sample_rate: tags.sample_rate,
            channels: tags.channels,
            bit_depth: tags.bit_depth,
            bitrate_kbps: tags.bitrate_kbps,
            file_size: file.size,
            mtime_ns: file.mtime_ns,
            replaygain: tags.replaygain,
            measured: None,
            unmeasurable: false,
            check: None,
            art_id: file.art_id,
            favorite: false,
            rating: 0,
            play_count: 0,
            last_played_at: None,
            added_at: now,
        },
        compilation: tags.compilation,
        art_from_folder: file.art_from_folder,
        correction: None,
    }
}

impl Inner {
    /// Does what a test left to be done at `place` (another thread's work, at the
    /// very moment where it matters). Nothing outside tests.
    #[cfg(test)]
    fn step_in(&self, place: &str) {
        let step = lock(&self.steps_in).remove(place);
        if let Some(step) = step {
            step();
        }
    }

    #[cfg(not(test))]
    #[inline]
    fn step_in(&self, _place: &str) {}

    fn notify(&self) {
        let notifier = self
            .notifier
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(notifier) = notifier {
            notifier();
        }
    }

    fn snapshot(&self) -> Arc<LibrarySnapshot> {
        Arc::clone(&self.snapshot.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// `gone`: the albums that are others now in this snapshot.
    fn replace_snapshot(&self, snapshot: LibrarySnapshot, gone: Vec<AlbumGone>) {
        let snapshot = Arc::new(snapshot);
        {
            let mut current = self.snapshot.write().unwrap_or_else(|e| e.into_inner());
            lock(&self.albums_gone).extend(gone);
            *current = snapshot;
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Rebuilds and publishes the snapshot if tracks changed since the last full build,
    /// then calls the notifier.
    fn publish(&self) {
        {
            let mut published = lock(&self.publish_lock);
            let (revision, entries) = {
                let mut state = lock(&self.state);
                if *published == Some(state.revision) {
                    (state.revision, None)
                } else {
                    let gone = state.albums_gone();
                    let entries: Vec<_> = state
                        .tracks
                        .values()
                        .map(|e| (Arc::clone(&e.track), Arc::clone(&e.index)))
                        .collect();
                    (state.revision, Some((entries, gone)))
                }
            };
            if let Some((entries, gone)) = entries {
                self.replace_snapshot(LibrarySnapshot::build(entries), gone);
                *published = Some(revision);
            }
        }
        self.notify();
    }

    /// Publishes changes to a track's play statistics, favourite flag and measured
    /// loudness without rebuilding the index.
    ///
    /// The values are read from the state here, under the publish lock, so that
    /// concurrent callers cannot publish in the wrong order. Only those fields are
    /// copied onto the track as it is currently published: if a scan has changed the
    /// track's tags in the meantime, the published track keeps matching its (old) index
    /// entries until the scan's own full publish replaces both together.
    fn publish_patch(&self, ids: &[TrackId]) {
        if ids.is_empty() {
            return;
        }
        {
            let _published = lock(&self.publish_lock);
            let snapshot = self.snapshot();
            let patched: Vec<Arc<Track>> = {
                let state = lock(&self.state);
                ids.iter()
                    .filter_map(|id| {
                        let current = &state.tracks.get(id)?.track;
                        let published = snapshot.get(*id)?;
                        if published.favorite == current.favorite
                            && published.rating == current.rating
                            && published.play_count == current.play_count
                            && published.last_played_at == current.last_played_at
                            && published.added_at == current.added_at
                            && published.measured == current.measured
                            && published.unmeasurable == current.unmeasurable
                            && published.check == current.check
                        {
                            return None;
                        }
                        let mut track = (**published).clone();
                        // What was measured belongs to one state of the file.
                        if published.mtime_ns == current.mtime_ns
                            && published.file_size == current.file_size
                        {
                            track.measured = current.measured;
                            track.unmeasurable = current.unmeasurable;
                            track.check = current.check;
                        }
                        track.favorite = current.favorite;
                        track.rating = current.rating;
                        track.play_count = current.play_count;
                        track.last_played_at = current.last_played_at;
                        track.added_at = current.added_at;
                        // Share the state's allocation when nothing else differs.
                        Some(if track == **current {
                            Arc::clone(current)
                        } else {
                            Arc::new(track)
                        })
                    })
                    .collect()
            };
            if patched.is_empty() {
                return;
            }
            self.replace_snapshot(snapshot.with_replaced(&patched), Vec::new());
        }
        self.notify();
    }

    /// Reloads the playlist cache from the database. Returns true if it changed.
    fn reload_playlists(&self) -> bool {
        // Held until what was read is in its place: an edit made in between, and shown
        // by its own reload, would be covered by the lists as they were before it.
        let db = lock(&self.db);
        let loaded = db
            .playlists()
            .and_then(|lists| Ok((lists, db.all_playlist_items()?)));
        let (lists, items) = match loaded {
            Ok(loaded) => loaded,
            Err(err) => {
                tracing::warn!(%err, "could not load playlists");
                return false;
            }
        };
        let mut data: Vec<PlaylistData> = lists
            .into_iter()
            .map(|(id, name)| PlaylistData {
                id,
                name,
                items: Vec::new(),
            })
            .collect();
        let position: HashMap<i64, usize> =
            data.iter().enumerate().map(|(i, p)| (p.id, i)).collect();
        for (playlist_id, item_id, track_id) in items {
            if let Some(&i) = position.get(&playlist_id) {
                data[i].items.push(PlaylistItem { item_id, track_id });
            }
        }
        self.step_in("playlists read");
        let mut current = lock(&self.playlists);
        if *current == data {
            return false;
        }
        *current = data;
        self.playlists_generation.fetch_add(1, Ordering::Release);
        true
    }

    /// Whether the user removed the song of this file from the library (see
    /// [`Inner::removed`]): a scan leaves such a file alone.
    pub(crate) fn is_removed(&self, path: &Path) -> bool {
        lock(&self.removed).contains(path)
    }

    /// Takes the files `gone` picks off the list of removed ones.
    fn forget_removed(&self, gone: impl Fn(&Path) -> bool) {
        let forgotten: Vec<PathBuf> = {
            let mut removed = lock(&self.removed);
            let forgotten: Vec<PathBuf> =
                removed.iter().filter(|path| gone(path)).cloned().collect();
            for path in &forgotten {
                removed.remove(path);
            }
            forgotten
        };
        if forgotten.is_empty() {
            return;
        }
        if let Err(err) = lock(&self.db).forget_removed_files(&forgotten) {
            // They are off the list for this run; the next run has those on it again
            // whose songs were not taken in until then (see `open_with_home`).
            tracing::warn!(%err, "the list of removed files could not be written");
        }
    }

    /// Files that have come into the library (`came`) under another spelling of a name on
    /// the list of removed ones (letters in the other case, a composed letter in its
    /// other form), on a disk that does not tell the two apart: the file was renamed, and
    /// is a new one as under any other name. The old name still answers there, so that
    /// it would never be found gone; and a file put under it later was passed over, while
    /// the song it had been went on as if it were that file.
    fn forget_removed_respelled(&self, came: &[PathBuf]) {
        if came.is_empty() {
            return;
        }
        let removed = {
            let removed = lock(&self.removed);
            if removed.is_empty() {
                return;
            }
            scan::Spellings::of(removed.iter().map(PathBuf::as_path))
        };
        let before: HashSet<&Path> = came
            .iter()
            .flat_map(|now| {
                let file = cue::backing_file(now);
                removed
                    .others_of(now)
                    .filter(move |old| scan::same_file(file, cue::backing_file(old)))
            })
            .collect();
        if !before.is_empty() {
            self.forget_removed(|path| before.contains(path));
        }
    }

    /// After a folder was scanned in full and shown to be the one the library knows
    /// (see `scan::finish_scan`): files that were removed from the library and are
    /// not on the disk any more are forgotten (a file that turns up under such a name
    /// later is a new one). For a CUE sheet's track that is the sheet.
    ///
    /// Not a file behind a link that leads nowhere just now (part of the collection
    /// on a drive that is away): like the folder's songs there, it is not gone. Nor
    /// is any file when nothing shows that the folder is the one known: at a path
    /// that a drive left empty no file is there, and the songs removed from that
    /// drive were back as new ones when it returned.
    pub(crate) fn forget_removed_that_are_gone(&self, root: &Path) {
        let gone = self.removed_that_are_gone(root);
        if !gone.is_empty() {
            self.forget_removed(|path| gone.contains(path));
        }
    }

    /// The files of a music folder that were removed from the library and are not where
    /// they were (those behind a link that leads nowhere just now left out).
    pub(crate) fn removed_that_are_gone(&self, root: &Path) -> HashSet<PathBuf> {
        let under_root: Vec<PathBuf> = lock(&self.removed)
            .iter()
            .filter(|path| path.starts_with(root))
            .cloned()
            .collect();
        under_root
            .into_iter()
            .filter(|path| {
                let file = cue::backing_file(path);
                matches!(
                    std::fs::metadata(file),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound
                ) && !scan::behind_broken_symlink(file, root)
            })
            .collect()
    }

    /// Writes scanned files to the database and the in-memory state, in one transaction.
    /// Returns `(track id, newly added)` per file, in order (empty if nothing was
    /// written). `touches` are unchanged files to mark as present and assign to
    /// `touch_root`. Nothing is written once `cancel` is set (checked under the database
    /// lock, see `Library::remove_folder`).
    fn commit_scanned(
        &self,
        files: Vec<ScannedFile>,
        touches: &[TrackId],
        touch_root: Option<i64>,
        cancel: Option<&AtomicBool>,
    ) -> Vec<(TrackId, bool)> {
        self.try_commit_scanned(files, touches, touch_root, cancel)
            .unwrap_or_default()
    }

    /// [`Inner::commit_scanned`], telling when the files could not be written (the
    /// database refused: it is locked, the disk is full): what was read of them is
    /// then not in the library, and whoever goes by its being there (a scan that is
    /// about to be recorded as one that saw the folder) must know.
    fn try_commit_scanned(
        &self,
        mut files: Vec<ScannedFile>,
        touches: &[TrackId],
        touch_root: Option<i64>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<(TrackId, bool)>, NotStored> {
        // (Files that are opened by hand are not cancelled.)
        let scanned = cancel.is_some();
        if scanned {
            // A scan: what the user removed from the library stays out (a CUE sheet
            // that is read again gives all of its tracks, the removed ones too).
            let removed = lock(&self.removed);
            if !removed.is_empty() {
                files.retain(|file| !removed.contains(&file.path));
            }
        } else {
            // Opened by hand: that takes a file back in, and it is removed no longer.
            let opened: HashSet<&Path> = files.iter().map(|file| file.path.as_path()).collect();
            self.forget_removed(|path| opened.contains(path));
        }
        if files.is_empty() && touches.is_empty() {
            return Ok(Vec::new());
        }
        let now = unix_now();
        let mut rows: Vec<StoredTrack> =
            files.into_iter().map(|file| to_stored(file, now)).collect();

        self.step_in("files to be stored");
        let mut db = lock(&self.db);
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Ok(Vec::new());
        }
        if scanned {
            // Asked again: a song that was removed while this waited for the database
            // would be written back as a new one. (Songs are removed under it.)
            let removed = lock(&self.removed);
            if !removed.is_empty() {
                rows.retain(|row| !removed.contains(&row.track.path));
            }
        }
        {
            // A folder may have been removed since the file was read; such a file is
            // kept as an individually registered one instead of failing the batch.
            let state = lock(&self.state);
            for row in &mut rows {
                if row.track.root_id.is_some_and(|id| state.root(id).is_none()) {
                    row.track.root_id = None;
                }
            }
        }
        let ids = match db.upsert_tracks(&rows) {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(%err, count = rows.len(), "could not store scanned tracks");
                self.counters
                    .errors
                    .fetch_add(rows.len() as u64, Ordering::Relaxed);
                return Err(NotStored);
            }
        };
        let touched = match db.adopt_tracks(touches, touch_root) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(%err, "could not update unchanged tracks");
                false
            }
        };

        // A file that is another now may be one that was here before (put back from a
        // copy, a sheet's cuts as they were): the database still has what was measured
        // and checked of it then. (Asked before the songs are locked.)
        let same_file =
            |a: &Track, b: &Track| a.mtime_ns == b.mtime_ns && a.file_size == b.file_size;
        let others: Vec<TrackId> = {
            let state = lock(&self.state);
            (rows.iter().zip(&ids))
                .filter(|(row, id)| {
                    let old = state.tracks.get(id);
                    old.is_some_and(|old| !same_file(&old.track, &row.track))
                })
                .map(|(_, &id)| id)
                .collect()
        };
        let known: HashMap<TrackId, Track> = (others.into_iter())
            .filter_map(|id| Some((id, db.get_track(id).ok()??.track)))
            .collect();

        let mut state = lock(&self.state);
        let mut committed = Vec::with_capacity(ids.len());
        let mut came = Vec::new();
        for (mut row, id) in rows.into_iter().zip(ids) {
            let track = &mut row.track;
            track.id = id;
            let is_new = match state.tracks.get(&id) {
                Some(old) => {
                    track.favorite = old.track.favorite;
                    track.rating = old.track.rating;
                    track.play_count = old.track.play_count;
                    track.last_played_at = old.track.last_played_at;
                    track.added_at = old.track.added_at;
                    // What was measured and checked stays valid as long as the file is
                    // the same (read again for its names: new tags, a sheet's titles).
                    if same_file(&old.track, track) {
                        track.measured = old.track.measured;
                        // (That it could not be read is no longer known of a file
                        // that was away and is back.)
                        track.unmeasurable = old.track.unmeasurable && old.track.available;
                        track.check = old.track.check;
                    } else if let Some(known) = known.get(&id) {
                        (track.measured, track.check) = (known.measured, known.check);
                    }
                    false
                }
                None => true,
            };
            if is_new {
                came.push(track.path.clone());
            }
            self.scan.note_stored(&state, &track.path);
            // (With the file's compilation mark, by which a corrected album is told.)
            state.insert_stored(row);
            committed.push((id, is_new));
        }
        if touched {
            for &id in touches {
                state.update(id, |t| {
                    // (Back after being away: whether it can be measured is to be
                    // found out again, see `revive`.)
                    t.unmeasurable &= t.available;
                    t.available = true;
                    t.root_id = touch_root;
                });
            }
        }
        // What is in the library as it was read just now is read by the rules of now:
        // it is owed no other reading for them (see `scan::TEXT_RULES`).
        if !committed.is_empty() {
            let mut owed = lock(&self.text_owed);
            if !owed.is_empty() {
                let before = owed.len();
                for (id, _) in &committed {
                    owed.remove(id);
                }
                if owed.len() != before {
                    self.text_owed_dirty.store(true, Ordering::Release);
                }
            }
        }
        // Files that came or changed have no print of the state they are in, and one
        // that is there again (a folder that was away) may never have had one: the
        // files that are away are passed over when the prints are made.
        if !committed.is_empty() || (touched && !touches.is_empty()) {
            self.prints_due.store(true, Ordering::Release);
        }
        drop(state);
        drop(db);
        self.forget_removed_respelled(&came);
        Ok(committed)
    }

    /// Marks tracks whose files are back as available. A file that could not be read
    /// for measuring while it was away (see `Track::unmeasurable`) is one to try
    /// again: what was remembered was that it was not there.
    fn revive(&self, ids: &[TrackId]) {
        if ids.is_empty() {
            return;
        }
        let mut db = lock(&self.db);
        match db.set_tracks_available(ids, true) {
            Ok(()) => {
                let mut state = lock(&self.state);
                for &id in ids {
                    state.update(id, |t| {
                        t.unmeasurable &= t.available;
                        t.available = true;
                    });
                }
                // (They may be without a print: see `commit_scanned`.)
                self.prints_due.store(true, Ordering::Release);
            }
            Err(err) => tracing::warn!(%err, "could not mark tracks available"),
        }
    }

    /// Removes tracks that others have taken the place of (a CUE sheet's audio file,
    /// now taken in as the sheet's tracks), each `(track, those that take its place)`,
    /// handing its places in playlists and its favourite mark over to them (see
    /// `Db::hand_over_track`). Returns how many went. Stops early once `cancel` is set.
    fn hand_over(&self, handovers: &[(TrackId, Vec<TrackId>)], cancel: &AtomicBool) -> usize {
        let mut done = 0;
        for (old, heirs) in handovers {
            let mut db = lock(&self.db);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            match db.hand_over_track(*old, heirs) {
                Ok((favorite, rating)) => {
                    let mut state = lock(&self.state);
                    for &heir in heirs {
                        state.update(heir, |t| {
                            t.favorite |= favorite;
                            if t.rating == 0 {
                                t.rating = rating;
                            }
                        });
                    }
                    state.remove(*old);
                    done += 1;
                }
                Err(err) => tracing::warn!(%err, "could not hand a replaced track over"),
            }
        }
        done
    }

    /// Reads again which tracks were played last, after a change to the history that is
    /// not a play. (It is made by then: a list that could not be read is read at the
    /// next start.)
    fn reload_recent_plays(&self, db: &Db) {
        match db.recent_plays(RECENT_PLAYS_KEPT) {
            Ok(recent) => *lock(&self.recent_plays) = recent,
            Err(err) => tracing::warn!(%err, "could not read what was played last"),
        }
    }

    /// Applies the missing-file policy to tracks whose files are gone. Each candidate
    /// is `(track id, must keep)`: tracks that must be kept, are favourites or are in a
    /// playlist stay in the library as unavailable; the others are removed from it.
    /// Returns `(marked unavailable, removed)`. Stops early once `cancel` is set.
    fn retire_missing(
        &self,
        candidates: &[(TrackId, bool)],
        cancel: &AtomicBool,
    ) -> (usize, usize) {
        /// Rows per lock hold, so other threads are never kept waiting for long.
        const CHUNK: usize = 500;
        let mut keep: Vec<TrackId> = Vec::new();
        let mut removable: Vec<TrackId> = Vec::new();
        for &(id, must_keep) in candidates {
            if must_keep {
                keep.push(id);
            } else {
                removable.push(id);
            }
        }

        let mut removed = 0;
        for chunk in removable.chunks(CHUNK) {
            let mut db = lock(&self.db);
            if cancel.load(Ordering::Relaxed) {
                return (0, removed);
            }
            match db.delete_unreferenced_tracks(chunk) {
                Ok(deleted) => {
                    let deleted: HashSet<TrackId> = deleted.into_iter().collect();
                    let mut state = lock(&self.state);
                    for id in chunk {
                        if deleted.contains(id) {
                            state.remove(*id);
                        } else {
                            keep.push(*id);
                        }
                    }
                    removed += deleted.len();
                }
                Err(err) => tracing::warn!(%err, "could not remove missing tracks"),
            }
        }

        let mut unavailable = 0;
        for chunk in keep.chunks(CHUNK) {
            let mut db = lock(&self.db);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let ids: Vec<TrackId> = {
                let state = lock(&self.state);
                chunk
                    .iter()
                    .copied()
                    .filter(|id| state.tracks.get(id).is_some_and(|e| e.track.available))
                    .collect()
            };
            match db.set_tracks_available(&ids, false) {
                Ok(()) => {
                    let mut state = lock(&self.state);
                    for &id in &ids {
                        state.update(id, |t| t.available = false);
                    }
                    unavailable += ids.len();
                }
                Err(err) => tracing::warn!(%err, "could not mark missing tracks"),
            }
        }
        (unavailable, removed)
    }

    /// Brings individually registered files under a music folder in line with the
    /// spelling the folder's scan uses. Such a file is stored under its resolved path;
    /// if the folder was added through a symbolic link (or any path that resolves
    /// differently), the scan would not recognise the row and add the file a second
    /// time. Also refreshes the folder's resolved path.
    fn adopt_respelled(&self, root_id: i64, root_path: &Path, cancel: &AtomicBool) {
        let canonical = resolve_dir(root_path);
        let moves: Vec<(TrackId, PathBuf)> = {
            let mut state = lock(&self.state);
            if let Some(root) = state.root_mut(root_id) {
                root.canonical.clone_from(&canonical);
            }
            if canonical == root_path {
                return;
            }
            state
                .tracks
                .values()
                .map(|entry| &entry.track)
                .filter(|t| t.root_id.is_none() && scan::is_walkable(&canonical, &t.path))
                .filter_map(|t| {
                    let relative = t.path.strip_prefix(&canonical).ok()?;
                    let respelled = root_path.join(relative);
                    state
                        .id_of_path(&respelled)
                        .is_none()
                        .then_some((t.id, respelled))
                })
                .collect()
        };
        for (id, path) in moves {
            let db = lock(&self.db);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let row = match db.get_track(id) {
                Ok(Some(row)) => row,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(%err, "could not read a track to adopt");
                    continue;
                }
            };
            // The album identity of an album without album artist depends on the path.
            let key = album_key(
                &row.track.album,
                &row.track.album_artist,
                row.compilation,
                &path,
            );
            match db.move_track(id, &path, key) {
                Ok(true) => {
                    let mut track = row.track;
                    track.path = path;
                    track.album_key = key;
                    let mut state = lock(&self.state);
                    let before = state.tracks.get(&id).map(|entry| entry.track.album_key);
                    let now = state.insert(track, row.art_from_folder).album_key;
                    if let Some(before) = before {
                        state.album_moved(before, now);
                    }
                }
                Ok(false) => {}
                Err(err) => tracing::warn!(%err, "could not adopt a track"),
            }
        }
    }

    /// Marks a folder as offline and its tracks as unavailable (they are kept).
    fn set_root_offline(&self, root_id: i64) {
        let changed = {
            let db = lock(&self.db);
            let (was_online, ids) = {
                let mut state = lock(&self.state);
                let Some(root) = state.root_mut(root_id) else {
                    return;
                };
                let was_online = std::mem::replace(&mut root.online, false);
                let ids: Vec<TrackId> = state
                    .tracks
                    .values()
                    .filter(|e| e.track.root_id == Some(root_id) && e.track.available)
                    .map(|e| e.track.id)
                    .collect();
                (was_online, ids)
            };
            if !ids.is_empty() {
                match db.set_root_available(root_id, false) {
                    Ok(()) => {
                        let mut state = lock(&self.state);
                        for id in &ids {
                            state.update(*id, |t| t.available = false);
                        }
                    }
                    Err(err) => tracing::warn!(%err, "could not mark tracks unavailable"),
                }
            }
            if was_online {
                self.folders_changed();
            }
            was_online || !ids.is_empty()
        };
        if changed {
            tracing::info!("music folder is offline; its tracks are kept as unavailable");
            self.publish();
        }
    }

    fn set_root_online(&self, root_id: i64) {
        let changed = lock(&self.state)
            .root_mut(root_id)
            .is_some_and(|root| !std::mem::replace(&mut root.online, true));
        if changed {
            self.folders_changed();
            self.notify();
        }
    }

    /// A music folder came or went (`Root::online`) with no track changing: what
    /// depends on it is to be asked again all the same (which songs are missing,
    /// and not away with their folder), so the library counts as changed.
    fn folders_changed(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Starts a library thread. False if it could not be started (`body` then never
    /// runs: whatever it was to release is the caller's to release).
    fn spawn(self: &Arc<Self>, name: &str, body: impl FnOnce(Arc<Inner>) + Send + 'static) -> bool {
        let inner = Arc::clone(self);
        match std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || body(inner))
        {
            Ok(handle) => {
                let mut threads = lock(&self.threads);
                threads.retain(|h| !h.is_finished());
                threads.push(handle);
                true
            }
            Err(err) => {
                tracing::error!(%err, thread = name, "could not start a library thread");
                false
            }
        }
    }

    /// Queues the regeneration of a missing artwork cache file. One worker thread
    /// serves the queue, so scrolling through many missing covers cannot start an
    /// unbounded number of threads; duplicate requests are ignored. True when the
    /// cover is now waiting to be made or being made; false for one that could not be
    /// made (see `ArtJobs::failed`) and while the library closes.
    fn request_art(&self, art_id: &str) -> bool {
        if self.shutdown.load(Ordering::Relaxed) {
            return false;
        }
        let mut jobs = lock(&self.art_jobs);
        if jobs.failed.contains(art_id) {
            return false;
        }
        if jobs.active.contains(art_id) {
            return true;
        }
        if jobs.pending.len() >= ART_QUEUE_LIMIT
            && let Some(dropped) = jobs.pending.pop_front()
        {
            // The oldest request was scrolled past long ago; it can be asked for again.
            jobs.active.remove(&dropped);
        }
        jobs.pending.push_back(art_id.to_string());
        jobs.active.insert(art_id.to_string());
        drop(jobs);
        self.art_wake.notify_one();
        true
    }

    /// Forgets the record of the CUE sheets under a music folder that is no longer one
    /// (saved at once: no scan of it comes to do it).
    fn forget_sheets_under(&self, root_path: &Path) {
        let forgot = {
            let mut read = lock(&self.sheets_read);
            let before = read.len();
            read.retain(|key, _| !Path::new(key).starts_with(root_path));
            read.len() != before
        };
        if forgot {
            self.sheets_dirty.store(true, Ordering::Release);
            self.save_sheet_records();
        }
    }

    /// Saves the record of read CUE sheets if it changed (see `sheets_read`).
    fn save_sheet_records(&self) {
        if !self.sheets_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let records: Vec<(String, SheetRecord)> = lock(&self.sheets_read)
            .iter()
            .map(|(key, record)| (key.clone(), record.clone()))
            .collect();
        let saved = serde_json::to_string(&records)
            .map_err(|err| err.to_string())
            .and_then(|json| {
                lock(&self.db)
                    .kv_set(SHEETS_READ_KEY, &json)
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = saved {
            tracing::warn!(%err, "could not save which CUE sheets were read");
            self.sheets_dirty.store(true, Ordering::Release);
        }
    }

    /// Saves the list of the tracks whose text is still to be read again, if it
    /// changed (see `text_owed`), without those that have left the library.
    pub(crate) fn save_text_owed(&self) {
        if !self.text_owed_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let listed: Vec<TrackId> = lock(&self.text_owed).iter().copied().collect();
        let mut owed: Vec<TrackId> = {
            let state = lock(&self.state);
            listed
                .into_iter()
                .filter(|id| state.tracks.contains_key(id))
                .collect()
        };
        owed.sort_unstable();
        lock(&self.text_owed).retain(|id| owed.binary_search(id).is_ok());
        let saved = serde_json::to_string(&owed)
            .map_err(|err| err.to_string())
            .and_then(|list| {
                lock(&self.db)
                    .kv_set(scan::TEXT_OWED_KEY, &list)
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = saved {
            // (The list on record is the longer one: at worst a file is read once
            // more by a later run.)
            tracing::warn!(%err, "could not save which songs' text is still to be read again");
            self.text_owed_dirty.store(true, Ordering::Release);
        }
    }

    /// Writes the followed links to the `kv` table if they are not the ones written
    /// there (see [`FollowedLink`]). Called whenever a scan or a folder's removal may
    /// have changed them.
    pub(crate) fn save_links(&self) {
        let Some(now) = links_as_kept(&lock(&self.state).links) else {
            return;
        };
        let mut saved = lock(&self.links_saved);
        if saved.as_deref() == Some(now.as_str()) {
            return;
        }
        match lock(&self.db).kv_set(FOLLOWED_LINKS_KEY, &now) {
            Ok(()) => *saved = Some(now),
            // (Tried again by the next scan; meanwhile the links are known for this
            // run, as they always were.)
            Err(err) => tracing::warn!(%err, "could not save the followed links"),
        }
    }

    /// Recreates one artwork cache file from any track that uses it.
    fn regenerate_art(&self, art_id: &str) -> bool {
        let track = lock(&self.state)
            .tracks
            .values()
            .find(|e| e.track.available && e.track.art_id.as_deref() == Some(art_id))
            .map(|e| Arc::clone(&e.track));
        let Some(track) = track else {
            return false;
        };
        // Outside the lock: for a track of a CUE sheet this reads the sheet.
        let source = track.audio_file();
        let produced = tags::read_picture(&source)
            .and_then(|bytes| self.art.store_embedded(&bytes))
            .or_else(|| {
                track
                    .file()
                    .parent()
                    .and_then(art::find_folder_image)
                    .and_then(|image| self.art.store_folder_image(&image))
            });
        // If the file's artwork changed the id differs; the next rescan fixes the
        // track's reference.
        produced.as_deref() == Some(art_id)
    }
}

/// Body of the artwork worker thread.
fn run_art_worker(inner: Arc<Inner>) {
    loop {
        let art_id = {
            let mut jobs = lock(&inner.art_jobs);
            loop {
                if inner.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(id) = jobs.pending.pop_back() {
                    break id;
                }
                jobs = inner.art_wake.wait(jobs).unwrap_or_else(|e| e.into_inner());
            }
        };
        let regenerated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inner.regenerate_art(&art_id)
        }))
        .unwrap_or(false);
        {
            let mut jobs = lock(&inner.art_jobs);
            jobs.active.remove(&art_id);
            if !regenerated {
                jobs.failed.insert(art_id.clone());
            }
        }
        // No file of the library has this picture: it may be the cover of a media
        // server's track, which is fetched again from where it came (by the thread
        // that fetches servers' covers, not here: a server may be slow or gone).
        // When it has come, whoever asked is told as for one that was made. (Only
        // now that the attempt is on record: its coming takes the record back.)
        if !regenerated {
            inner.refetch_remote_art(&art_id);
        }
        // A cover made before pictures were turned upright that could not be made
        // again (it is a server's, or the disk of its songs is away) is shown as it
        // is: whoever asked for it is told to ask again, as for one that was made
        // (see `Library::load_art_rgba`).
        if regenerated || inner.art.made_before(&art_id) {
            inner.art_generation.fetch_add(1, Ordering::Release);
            inner.notify();
        }
        if !regenerated {
            tracing::debug!("artwork could not be regenerated from its track");
        }
    }
}

/// The music library. Cheap to share (`Arc<Library>`); every method may be called from
/// any thread. Methods that touch the database or files are quick but not free — call
/// them from the UI thread only in response to user actions, not per frame. Per-frame
/// reads should use [`Library::snapshot`] and the generation counters.
pub struct Library {
    inner: Arc<Inner>,
}

impl Library {
    /// Opens (or creates) the library. Loads all tracks and builds the first snapshot
    /// before returning; no scan is started.
    pub fn open(paths: LibraryPaths) -> Result<(Arc<Library>, OpenReport), LibraryError> {
        Self::open_with_home(paths, None, &[])
    }

    /// [`Library::open`] where the music lies in a folder that moves (`home`: the
    /// container of an iPhone app, which is given another path when the app is updated
    /// or restored). The library's paths below the folder it was in last time are
    /// brought along to where it is now before anything is read.
    pub fn open_in_home(
        paths: LibraryPaths,
        home: &Path,
    ) -> Result<(Arc<Library>, OpenReport), LibraryError> {
        Self::open_with_home(paths, Some(home), &[])
    }

    /// [`Library::open_in_home`] where music folders outside `home` may have been moved
    /// too (`moved`: where each was, and where it is now). Those are folders the system
    /// can still tell after a move: the ones linked on an iPhone. What is known about
    /// their songs stays with them. A folder that cannot be followed (something is
    /// known at its new place already) is left as it was.
    pub fn open_following(
        paths: LibraryPaths,
        home: Option<&Path>,
        moved: &[(PathBuf, PathBuf)],
    ) -> Result<(Arc<Library>, OpenReport), LibraryError> {
        Self::open_with_home(paths, home, moved)
    }

    fn open_with_home(
        paths: LibraryPaths,
        home: Option<&Path>,
        moved_folders: &[(PathBuf, PathBuf)],
    ) -> Result<(Arc<Library>, OpenReport), LibraryError> {
        fs::create_dir_all(&paths.data_dir)?;
        if let Err(err) = fs::create_dir_all(&paths.cache_dir) {
            tracing::warn!(%err, "could not create the cache directory; artwork is disabled");
        }
        let opened = Db::open(&paths.data_dir.join(DB_FILE_NAME))?;
        let mut db = opened.db;
        // Prints made another way than prints are made now tell nothing of a file
        // (a scan would take every moved file for another song): they are made anew.
        match db.keep_prints_of(crate::audio::decoder::PRINT_VERSION) {
            Ok(true) => tracing::info!("the sound prints were of another kind; they are made anew"),
            Ok(false) => {}
            Err(err) => tracing::warn!(%err, "could not check the kind of the sound prints"),
        }
        // (Asked before the paths are changed, where they may be: the keys of now cannot
        // be made any more after that.)
        let corrected_albums = if home.is_some() || !moved_folders.is_empty() {
            corrected_album_keys(&db).unwrap_or_else(|error| {
                tracing::warn!("the corrected albums' keys could not be read: {error}");
                HashMap::new()
            })
        } else {
            HashMap::new()
        };
        let mut paths_moved = false;
        if let Some(home) = home {
            let moved = db.follow_home(home, SHEETS_READ_KEY)?;
            if moved > 0 {
                paths_moved = true;
                tracing::info!(
                    moved,
                    "the library's folder has moved: its paths were brought along"
                );
            }
        }
        for (before, now) in moved_folders {
            match db.follow_folder(before, now, now, SHEETS_READ_KEY) {
                Ok(followed) if followed.paths == 0 => {}
                Ok(followed) => {
                    paths_moved = true;
                    tracing::info!(
                        moved = followed.paths,
                        "a music folder was moved: its paths were brought along"
                    );
                }
                Err(error) => {
                    tracing::warn!("a music folder that was moved cannot be followed: {error}");
                }
            }
        }
        // An album without an album artist is told apart by its folder, and its key
        // is made of the folder's path. The paths have just become others: the keys
        // follow, all of them, or a song read after this (added to such a folder,
        // or its tags changed) would have the key of the new path and stand apart
        // from the album it belongs to.
        let album_keys_changed = if paths_moved {
            rekey_albums(&mut db, &corrected_albums).unwrap_or_else(|error| {
                tracing::warn!("the albums' keys could not follow the moved paths: {error}");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let mut report = OpenReport {
            recovered_corrupt_db: opened.recovered_corrupt_db,
            restored_from: opened.restored_from,
            migrated_from: opened.migrated_from,
            album_keys_changed,
        };

        let mut state = State::default();
        let roots = db.roots()?;
        let folders: Vec<PathBuf> = roots.iter().map(|root| root.path.clone()).collect();
        let answers = asked_together(&folders, FOLDERS_ANSWER_WITHIN, |path| {
            (path.is_dir(), resolve_dir(path))
        });
        for (root, answer) in roots.into_iter().zip(answers) {
            let (online, canonical) = answer.unwrap_or_else(|| {
                tracing::warn!(
                    root_id = root.id,
                    "a music folder did not answer in time; it counts as not there for now"
                );
                (false, root.path.clone())
            });
            state.roots.push(RootState {
                id: root.id,
                path: root.path,
                canonical,
                online,
                last_scan_at: root.last_scan_at,
                unconfirmed_after: root.unconfirmed_after,
            });
        }
        let offline: HashSet<i64> = state
            .roots
            .iter()
            .filter(|root| !root.online)
            .map(|root| root.id)
            .collect();
        let verbatim: HashSet<i64> = state
            .roots
            .iter()
            .filter(|root| plain_path(&root.path).is_some())
            .map(|root| root.id)
            .collect();
        let mut stale_offline: HashSet<i64> = HashSet::new();
        let mut made_plain = 0;
        for stored in db.load_tracks()? {
            let mut track = stored.track;
            // A file opened by itself on Windows was kept, up to 0.3.1, under the
            // verbatim form of its path, as the system resolved it. Every path is in
            // the plain form now (see `resolved`), and beside those such a row is a
            // second path for its file: opened again, or met by the scan of a folder
            // added since, the file would be a new song next to the old one. The row
            // gets the plain path (unless another row has it), and with it the album
            // that goes by its folder. (Not a song of a folder that is itself kept in
            // the verbatim form: the scan names its files by the folder's path, and
            // the file of such a song would be the new one.)
            if track.root_id.is_none_or(|root| !verbatim.contains(&root))
                && let Some(plain) = plain_path(&track.path)
            {
                let key = album_key(
                    &track.album,
                    &track.album_artist,
                    stored.compilation,
                    &plain,
                );
                match db.move_track(track.id, &plain, key) {
                    Ok(true) => {
                        if key != track.album_key {
                            report.album_keys_changed.push((track.album_key, key));
                        }
                        track.path = plain;
                        track.album_key = key;
                        made_plain += 1;
                    }
                    Ok(false) => {}
                    Err(err) => tracing::warn!(%err, "a track's path could not be made plain"),
                }
            }
            if track.available
                && let Some(root_id) = track.root_id
                && offline.contains(&root_id)
            {
                track.available = false;
                stale_offline.insert(root_id);
            }
            state.insert_stored(StoredTrack {
                track,
                compilation: stored.compilation,
                art_from_folder: stored.art_from_folder,
                correction: stored.correction,
            });
        }
        if made_plain > 0 {
            tracing::info!(
                tracks = made_plain,
                "paths kept in the system's verbatim form were made plain"
            );
            report.album_keys_changed.sort_unstable();
            report.album_keys_changed.dedup();
        }
        for root_id in stale_offline {
            db.set_root_available(root_id, false)?;
        }
        let text_owed = text_owed_at_open(&db, &state);
        let links_saved = db.kv_get(FOLLOWED_LINKS_KEY).unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read the record of followed links");
            None
        });
        state.links = links_kept(links_saved.as_deref(), &state.roots);

        let sheets_read: HashMap<String, SheetRecord> = db
            .kv_get(SHEETS_READ_KEY)
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str::<Vec<(String, SheetRecord)>>(&json).ok())
            .map(|records| records.into_iter().collect())
            .unwrap_or_default();
        let mut removed: HashSet<PathBuf> = db
            .removed_files()
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not read the list of removed files");
                Vec::new()
            })
            .into_iter()
            .collect();
        // A song that is in the library is not removed from it: its file was taken in
        // again while the list could not be written (see `forget_removed`). Left on the
        // list it would be counted as removed, and no scan would write what changes in
        // its file.
        let back: Vec<PathBuf> = match removed.is_empty() {
            true => Vec::new(),
            false => (state.tracks.values())
                .filter_map(|entry| removed.take(&entry.track.path))
                .collect(),
        };
        if let Err(err) = db.forget_removed_files(&back) {
            tracing::warn!(%err, "the list of removed files could not be put right");
        }
        let recent_plays = db.recent_plays(RECENT_PLAYS_KEPT).unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read play history");
            Vec::new()
        });
        // Servers' tracks are kept for the saved queue only: what it does not name of
        // an earlier run goes now.
        if let Err(err) = db.prune_remote_tracks() {
            tracing::warn!(%err, "could not forget servers' tracks that are not queued");
        }
        let remote = remote::Catalog::from_rows(db.remote_tracks().unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read the servers' tracks");
            Vec::new()
        }));
        let inner = Arc::new(Inner {
            db_path: paths.data_dir.join(DB_FILE_NAME),
            db: Mutex::new(db),
            state: Mutex::new(state),
            snapshot: RwLock::new(LibrarySnapshot::empty()),
            publish_lock: Mutex::new(None),
            generation: AtomicU64::new(0),
            playlists: Mutex::new(Vec::new()),
            playlists_generation: AtomicU64::new(0),
            notifier: RwLock::new(None),
            remote: Mutex::new(remote),
            remote_generation: AtomicU64::new(0),
            art: ArtCache::new(&paths.cache_dir),
            art_jobs: Mutex::new(ArtJobs::default()),
            art_wake: Condvar::new(),
            art_generation: AtomicU64::new(0),
            scan: ScanQueue::default(),
            counters: Counters::default(),
            loudness: loudness::LoudnessJob::default(),
            checks: check::CheckJob::default(),
            skipped: Mutex::new(HashMap::new()),
            recently_added: Mutex::new(std::collections::VecDeque::new()),
            recent_plays: Mutex::new(recent_plays),
            counted_plays: Mutex::new(HashMap::new()),
            merged: Mutex::new(HashMap::new()),
            places_brought: Mutex::new(Vec::new()),
            removed: Mutex::new(removed),
            sheets_read: Mutex::new(sheets_read),
            sheets_dirty: AtomicBool::new(false),
            links_saved: Mutex::new(links_saved),
            text_owed: Mutex::new(text_owed),
            text_owed_dirty: AtomicBool::new(false),
            prints_due: AtomicBool::new(true),
            albums_gone: Mutex::new(Vec::new()),
            #[cfg(test)]
            panic_in_next_scan: AtomicBool::new(false),
            #[cfg(test)]
            steps_in: Mutex::new(HashMap::new()),
            fail_reading: Mutex::new(HashSet::new()),
            publish_interval_ms: AtomicU64::new(scan::PUBLISH_INTERVAL.as_millis() as u64),
            tag_reads: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            watch_tx: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
        });
        inner.publish();
        inner.reload_playlists();
        tracing::info!(
            tracks = inner.snapshot().len(),
            roots = lock(&inner.state).roots.len(),
            "library opened"
        );

        inner.spawn("oneum-scan", scan::run_scan_thread);
        inner.spawn("oneum-art", run_art_worker);
        inner.spawn("oneum-art-cleanup", |inner| {
            let mut referenced: HashSet<String> = lock(&inner.state)
                .tracks
                .values()
                .filter_map(|e| e.track.art_id.clone())
                .collect();
            // The covers of servers' tracks in the queue are kept too.
            referenced.extend(lock(&inner.remote).art_ids().cloned());
            inner.art.cleanup(&referenced, &inner.shutdown);
        });

        Ok((Arc::new(Library { inner }), report))
    }

    /// Registers a callback that is called from any thread whenever the snapshot, the
    /// scan status, the folders or the playlists change.
    pub fn set_notifier(&self, f: Box<dyn Fn() + Send + Sync>) {
        *self
            .inner
            .notifier
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::from(f));
    }

    /// The current snapshot. Never blocks on scanning or database work.
    pub fn snapshot(&self) -> Arc<LibrarySnapshot> {
        self.inner.snapshot()
    }

    /// Increases every time the snapshot is replaced, and when a music folder comes
    /// or goes (which songs are missing then changes, though no track does).
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// The current snapshot, and the albums that are others in it: those that are gone
    /// because a scan found their songs on others (new tags, a folder with another
    /// name), because their music folder was moved ([`Library::follow_folder`]), or
    /// because the listener corrected their songs or linked or folded them into those
    /// of others, each with the one most of its songs are on now, in the order in which
    /// it was found; told once. As `OpenReport::album_keys_changed` for what is kept
    /// elsewhere under an album's key (a pin, an open page), but while the app runs.
    ///
    /// The two are of one moment: the page of an album that is gone is never without
    /// the album it is now.
    pub fn take_snapshot(&self) -> (Arc<LibrarySnapshot>, Vec<AlbumGone>) {
        let snapshot = (self.inner.snapshot.read()).unwrap_or_else(|e| e.into_inner());
        let gone = std::mem::take(&mut *lock(&self.inner.albums_gone));
        (Arc::clone(&snapshot), gone)
    }

    /// Increases on any change to playlists or their items.
    pub fn playlists_generation(&self) -> u64 {
        self.inner.playlists_generation.load(Ordering::Acquire)
    }

    // ---- folders and scanning ------------------------------------------------------

    pub fn roots(&self) -> Vec<Root> {
        let snapshot = self.inner.snapshot();
        lock(&self.inner.state)
            .roots
            .iter()
            .map(|root| Root {
                id: root.id,
                path: root.path.clone(),
                online: root.online,
                track_count: snapshot.root_track_count(root.id),
                last_scan_at: root.last_scan_at,
            })
            .collect()
    }

    /// Adds a music folder and starts scanning it in the background.
    pub fn add_folder(&self, path: &Path) -> Result<i64, LibraryError> {
        let path = m3u::lexical_normalize(&std::path::absolute(path)?);
        // (In the plain form, as every path: see `resolved`.)
        let path = plain_path(&path).unwrap_or(path);
        if !path.is_dir() {
            return Err(LibraryError::NotADirectory);
        }
        // Compare resolved paths so that a folder cannot be added twice through a
        // symbolic link; the path is stored as the user gave it. Paths are resolved
        // here, before any lock is taken (the existing folders carry theirs).
        let resolved = resolve_dir(&path);
        let id = {
            let db = lock(&self.inner.db);
            let mut state = lock(&self.inner.state);
            for root in &state.roots {
                let existing = &root.canonical;
                if *existing == resolved || root.path == path {
                    return Err(LibraryError::AlreadyAdded);
                }
                if resolved.starts_with(existing) || path.starts_with(&root.path) {
                    return Err(LibraryError::InsideExistingFolder(root.path.clone()));
                }
                if existing.starts_with(&resolved) || root.path.starts_with(&path) {
                    return Err(LibraryError::ContainsExistingFolder(root.path.clone()));
                }
            }
            let id = db.insert_root(&path)?;
            state.roots.push(RootState {
                id,
                path,
                canonical: resolved,
                online: true,
                last_scan_at: None,
                unconfirmed_after: None,
            });
            id
        };
        tracing::info!(root_id = id, "music folder added");
        self.inner.scan.request_root(&self.inner.counters, id, None);
        self.poke_watcher();
        self.inner.notify();
        Ok(id)
    }

    /// Removes a music folder and its tracks from the library. Files on disk are never
    /// touched. Playlist entries, history and queue entries of those tracks go with them.
    pub fn remove_folder(&self, root_id: i64) -> Result<(), LibraryError> {
        // Forget the folder first: from here on no new scan of it can start, and the
        // watcher stops caring about it. Then stop a scan that is already running;
        // its batches check the cancel flag under the database lock. The scan is told
        // to stop before the database is let go: a batch that got the database in
        // between found the folder gone and its scan still wanted, and its files went
        // in as files opened by themselves, which stayed when the folder's rows went.
        // (The scan queue's own lock is taken inside the database lock here and
        // nowhere the other way round.)
        let (at, root, links) = {
            let _db = lock(&self.inner.db);
            let removed = {
                let mut state = lock(&self.inner.state);
                let Some(at) = state.roots.iter().position(|root| root.id == root_id) else {
                    return Err(LibraryError::NotFound);
                };
                let root = state.roots.remove(at);
                let (links, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.links)
                    .into_iter()
                    .partition(|link| link.root_id == root_id);
                state.links = kept;
                (at, root, links)
            };
            self.inner.scan.cancel_root(root_id);
            removed
        };
        self.hand_to_twins(root_id);

        // The app quits while the songs were being handed over (their files may be
        // read for that): the folder is not removed, so that no song goes without
        // what was done with it. It is there again at the next start.
        let interrupted = self.inner.shutdown.load(Ordering::Relaxed);
        let removed = if interrupted {
            Err(LibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "the app quit while the folder was being removed",
            )))
        } else {
            self.delete_folder_rows(root_id)
        };
        if let Err(error) = removed {
            // The folder is still in the database with all of its tracks (the database
            // is locked, the disk full; nothing is deleted unless all of it is): it
            // stays a music folder, as before it was to be removed. The scan that was
            // stopped above is started again.
            tracing::warn!(root_id, %error, "a music folder could not be removed; it is kept");
            {
                let mut state = lock(&self.inner.state);
                let at = at.min(state.roots.len());
                state.roots.insert(at, root);
                state.links.extend(links);
            }
            self.inner.save_links();
            self.inner
                .scan
                .request_root(&self.inner.counters, root_id, None);
            self.inner.reload_playlists();
            self.poke_watcher();
            self.inner.publish();
            return Err(error);
        }
        self.inner.forget_sheets_under(&root.path);
        self.inner.save_links();
        // What was removed from this folder song by song: with the folder gone nothing
        // scans it, and added again it is taken in whole.
        self.inner
            .forget_removed(|path| path.starts_with(&root.path));
        tracing::info!(root_id, "music folder removed from the library");
        self.inner.reload_playlists();
        self.poke_watcher();
        self.inner.publish();
        Ok(())
    }

    /// Before a music folder goes: what the listener did with its songs (favourites,
    /// ratings, plays, places in playlists and in the queue, corrected details) is
    /// handed to the same files in the other music folders, where a file there is
    /// plainly the same one (as a moved file is told, see `scan::match_relinks`, and
    /// not where its sound is known to be other, see `scan::SoundCheck`). A collection
    /// that was copied to a new place, the new folder added and the old one taken away,
    /// would otherwise be the copies with nothing attached. The copy keeps its row
    /// (it may be the song that is playing) and takes the marks over; songs nothing
    /// was done with go with their folder.
    fn hand_to_twins(&self, root_id: i64) {
        let marked = match lock(&self.inner.db).marked_tracks_of_root(root_id) {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(%err, "could not look for the songs to hand over");
                return;
            }
        };
        if marked.is_empty() {
            return;
        }
        let (leaving, staying) = {
            let state = lock(&self.inner.state);
            let leaving: Vec<Arc<Track>> = marked
                .iter()
                .filter_map(|id| state.tracks.get(id).map(Entry::as_file))
                .collect();
            let staying: Vec<Arc<Track>> = state
                .tracks
                .values()
                .map(Entry::as_file)
                .filter(|track| track.available && track.root_id != Some(root_id))
                .collect();
            (leaving, staying)
        };
        let mut handed = 0;
        // (Reading the files for their sound stops when the app quits: then nothing is
        // handed over, and the folder is not removed either, see `remove_folder`.)
        let sounds = scan::SoundCheck::new(&self.inner, &self.inner.shutdown);
        let pairs = scan::match_relinks_unless(&leaving, &staying, |gone, there| {
            sounds.differ(gone, there)
        });
        sounds.keep_made(&[]);
        let mut albums = HashSet::new();
        for (gone, keep) in pairs {
            if self.inner.shutdown.load(Ordering::Relaxed) {
                break;
            }
            let mut db = lock(&self.inner.db);
            match db.absorb_track(keep, gone) {
                Ok(Some(row)) => {
                    note_merged(&self.inner, gone, keep);
                    let mut state = lock(&self.inner.state);
                    let left = state.remove(gone);
                    let now = loudness::insert_merged(&mut state, row, &mut albums);
                    if let Some(left) = left {
                        state.album_moved(left.album_key, now);
                    }
                    handed += 1;
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "could not hand a song over to its copy"),
            }
        }
        self.inner.forget_albums(&albums);
        if handed > 0 {
            tracing::info!(
                handed,
                "songs of a folder that goes live on in their copies"
            );
        }
    }

    /// Deletes a music folder and its tracks from the database, all of it or nothing,
    /// and then the tracks from memory. It is one transaction on purpose, though a
    /// large folder keeps the database busy for it: deleted in parts, a failure half
    /// way would leave the first parts gone for good, and with them the favourites,
    /// play counts and playlist entries of those songs, which no scan brings back.
    /// How long that is, measured: a folder of 50,000 songs with 10,000 playlist
    /// entries and 25,000 plays is deleted in about a tenth of a second.
    fn delete_folder_rows(&self, root_id: i64) -> Result<(), LibraryError> {
        let mut db = lock(&self.inner.db);
        db.delete_root_with_tracks(root_id)?;
        let mut state = lock(&self.inner.state);
        let ids: Vec<TrackId> = state
            .tracks
            .values()
            .filter(|e| e.track.root_id == Some(root_id))
            .map(|e| e.track.id)
            .collect();
        for id in ids {
            state.remove(id);
        }
        Ok(())
    }

    /// Starts an incremental background scan of every music folder (folders that are
    /// offline get their tracks marked unavailable) and re-checks individually added
    /// files. Requests made while a scan is running are queued and merged.
    pub fn rescan(&self) {
        // Asked for: a file that could not be opened is tried again (what was wrong
        // may have been put right without the file's time changing).
        lock(&self.inner.skipped).retain(|_, skipped| !skipped.is_temporary());
        let roots: Vec<i64> = lock(&self.inner.state).roots.iter().map(|r| r.id).collect();
        for id in roots {
            self.inner.scan.request_root(&self.inner.counters, id, None);
        }
        self.inner.scan.request_loose(&self.inner.counters);
        self.inner.notify();
    }

    pub fn scan_status(&self) -> ScanStatus {
        let (running, current_root) = self.inner.scan.status();
        let c = &self.inner.counters;
        ScanStatus {
            running,
            files_found: c.files_found.load(Ordering::Relaxed),
            files_done: c.files_done.load(Ordering::Relaxed),
            tracks_added: c.tracks_added.load(Ordering::Relaxed),
            tracks_updated: c.tracks_updated.load(Ordering::Relaxed),
            unsupported: c.unsupported.load(Ordering::Relaxed),
            errors: c.errors.load(Ordering::Relaxed),
            current_root,
        }
    }

    /// Blocks until no scan is running or queued. Returns false if `timeout` elapsed
    /// first. Not for the UI thread; meant for tools and tests.
    pub fn wait_for_scan(&self, timeout: Duration) -> bool {
        self.inner.scan.wait_idle(timeout)
    }

    /// Makes the prints of the sound of every file that has none (see
    /// `audio::decoder::sound_print`), and returns when all are made. The scan thread
    /// does this by itself when it has nothing else to do; this is for tools and
    /// tests, which cannot wait for that. Not for the UI thread.
    pub fn fill_sound_prints(&self) {
        scan::fill_prints(&self.inner, &|| false);
    }

    /// Starts the file watcher and the periodic folder online/offline check. Calling it
    /// again has no effect.
    pub fn start_watching(&self) {
        if self.inner.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let mut slot = lock(&self.inner.watch_tx);
        if slot.is_some() {
            return;
        }
        let (tx, rx) = channel();
        *slot = Some(tx.clone());
        drop(slot);
        self.inner.spawn("oneum-watch", move |inner| {
            watch::run_watch_thread(inner, rx, tx);
        });
    }

    fn poke_watcher(&self) {
        if let Some(tx) = lock(&self.inner.watch_tx).as_ref() {
            let _ = tx.send(WatchMsg::Reconcile);
        }
    }

    /// Stops all background threads and flushes the database. The library can still be
    /// read afterwards, but nothing is scanned or watched any more. Also runs on drop.
    pub fn shutdown(&self) {
        if self.inner.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.scan.stop();
        // The runs that read whole files stop in the middle of the file they are at
        // (their own flags are what the decoding looks at; the shutdown flag only
        // keeps them from beginning another file).
        self.inner.loudness.cancel();
        self.inner.checks.cancel();
        if let Some(tx) = lock(&self.inner.watch_tx).take() {
            let _ = tx.send(WatchMsg::Stop);
        }
        // Taking the lock first makes sure the worker is either before its check of the
        // shutdown flag or already waiting, so the wake-up cannot be missed.
        drop(lock(&self.inner.art_jobs));
        self.inner.art_wake.notify_all();
        let handles = std::mem::take(&mut *lock(&self.inner.threads));
        let current = std::thread::current().id();
        // Waited for, but not without end: a thread in the middle of reading a file on
        // a network volume that went away does not come back until the system gives
        // up on it, and quitting must not wait for that. Such a thread holds no lock
        // (none is held across reading a file) and ends with the process.
        let deadline = std::time::Instant::now() + SHUTDOWN_PATIENCE;
        for handle in handles {
            if handle.thread().id() == current {
                continue;
            }
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                tracing::warn!(
                    thread = handle.thread().name().unwrap_or("?"),
                    "a library thread did not stop; leaving it"
                );
            }
        }
        if let Err(err) = lock(&self.inner.db).checkpoint() {
            tracing::debug!(%err, "final checkpoint failed");
        }
    }

    // ---- tracks --------------------------------------------------------------------

    /// Registers individual audio files (not tied to a music folder) and returns their
    /// ids in input order, skipping files that are unreadable or unsupported. Files the
    /// library already knows are reused, also when they are named through a symbolic
    /// link, in different letter case on a case-insensitive volume, or in another
    /// Unicode form: a path is resolved to its on-disk spelling before it is compared
    /// or stored. Blocking: reads the files.
    ///
    /// The audio file of a CUE sheet in a music folder is in the library as the sheet's
    /// tracks: it stands for them (not added alone, which its scan would undo).
    pub fn import_files(&self, paths: &[PathBuf]) -> Vec<TrackId> {
        self.import_paths(paths).into_iter().flatten().collect()
    }

    /// The tracks each path stands for, in input order: one, the tracks of the CUE
    /// sheet a file is the audio of, or none (unreadable, unsupported, not there).
    pub fn import_paths(&self, paths: &[PathBuf]) -> Vec<Vec<TrackId>> {
        /// Files per database transaction.
        const BATCH: usize = 200;
        let inner = &self.inner;
        let lookup = |path: &Path| -> Option<(TrackId, bool)> {
            let state = lock(&inner.state);
            let id = state.id_of_path(path)?;
            state.tracks.get(&id).map(|e| (id, e.track.available))
        };
        // The track that is `path` under another spelling: its path differs only in
        // what a disk may not tell apart, and both name one file. Not every system
        // hands a path back in the disk's own spelling (Linux and Android give it as
        // it was asked for, a Mac and Windows as the disk has it), and the library's
        // spelling may be an older one than the disk's (a folder renamed in its
        // letters' case since it was scanned). Looked for among the tracks `alike`
        // passes, which is to be cheap and narrow: a path is folded only for those,
        // and the disk asked only about the ones that fold alike.
        let known_otherwise = |path: &Path, alike: &dyn Fn(&Track) -> bool| {
            let folded = scan::folded_spelling(path);
            let candidates: Vec<(TrackId, bool, PathBuf)> = lock(&inner.state)
                .tracks
                .values()
                .map(|entry| &entry.track)
                .filter(|track| alike(track))
                .filter(|track| track.path != path && scan::folded_spelling(&track.path) == folded)
                .map(|track| (track.id, track.available, track.path.clone()))
                .collect();
            let file = cue::backing_file(path);
            candidates
                .into_iter()
                .find(|(_, _, other)| scan::same_file(file, cue::backing_file(other)))
                .map(|(id, available, _)| (id, available))
        };

        // Pass 1: find out which paths the library already has. A path that is not
        // known as written is resolved to its on-disk spelling (symbolic links, letter
        // case on a case-insensitive volume, Unicode form) and looked up again under
        // the spelling the library uses for that location; and where that is not the
        // library's spelling either, the file is looked for under another one. No lock
        // is held while the file system is asked.
        let mut results: Vec<Vec<TrackId>> = vec![Vec::new(); paths.len()];
        // The CUE sheets of a folder, as (audio file, sheet, its track numbers).
        let mut sheets_of: HashMap<PathBuf, Vec<FolderSheet>> = HashMap::new();
        let mut revive: Vec<TrackId> = Vec::new();
        // New files: library path -> (folder it belongs to, result slots waiting for it).
        let mut fresh: Vec<(PathBuf, Option<i64>, Vec<usize>)> = Vec::new();
        let mut fresh_index: HashMap<PathBuf, usize> = HashMap::new();
        // Tracks of CUE sheets that are not in the library, by sheet: (the sheet, the
        // folder it belongs to, the track numbers asked for with their result slots).
        type SheetWanted = (PathBuf, Option<i64>, Vec<(u32, usize)>);
        let mut fresh_sheets: Vec<SheetWanted> = Vec::new();
        for (slot, path) in paths.iter().enumerate() {
            let Ok(absolute) = std::path::absolute(path) else {
                continue;
            };
            let absolute = m3u::lexical_normalize(&absolute);
            let mut known = lookup(&absolute);
            let mut location = None;
            // A track of a CUE sheet, as a playlist written by this app names it
            // (`…/Album.cue/03`): the sheet is the file to find.
            if known.is_none()
                && let (Some(sheet), Some(number)) =
                    (cue::sheet_of(&absolute), cue::track_number(&absolute))
            {
                let Ok(canonical) = resolved(sheet) else {
                    continue; // the sheet does not exist
                };
                let (sheet_path, root_id) = lock(&inner.state).library_path(&canonical);
                let track_path = cue::track_path(&sheet_path, number);
                known = lookup(&track_path).or_else(|| {
                    // (Among the tracks of that number of the library's sheets.)
                    known_otherwise(&track_path, &|track| {
                        track.path.file_name() == track_path.file_name()
                    })
                });
                if known.is_none() {
                    match fresh_sheets
                        .iter_mut()
                        .find(|(path, _, _)| *path == sheet_path)
                    {
                        Some((_, _, wanted)) => wanted.push((number, slot)),
                        None => fresh_sheets.push((sheet_path, root_id, vec![(number, slot)])),
                    }
                    continue;
                }
            } else if known.is_none()
                && let Ok(canonical) = resolved(&absolute)
            {
                let (library_path, root_id) = lock(&inner.state).library_path(&canonical);
                known = lookup(&library_path).or_else(|| {
                    // (Among the tracks of the file's size.)
                    let size = fs::metadata(&library_path).ok()?.len();
                    known_otherwise(&library_path, &|track| track.file_size == size)
                });
                location = Some((library_path, root_id));
            }
            if let Some((id, available)) = known {
                results[slot] = vec![id];
                if !available && absolute.is_file() && !revive.contains(&id) {
                    revive.push(id);
                }
                continue;
            }
            let Some((library_path, root_id)) = location else {
                continue; // the file does not exist
            };
            if !tags::has_audio_extension(&library_path) {
                continue;
            }
            // The audio file of a CUE sheet in a music folder: it is the sheet's tracks.
            if root_id.is_some()
                && let Some(folder) = library_path.parent()
            {
                let sheets = sheets_of
                    .entry(folder.to_path_buf())
                    .or_insert_with(|| sheets_in(inner, folder));
                let size = sheets
                    .iter()
                    .any(|sheet| matches!(sheet.file, SheetFile::OfSize(_)))
                    .then(|| fs::metadata(&library_path).map(|meta| meta.len()).ok())
                    .flatten();
                // The first sheet (by name) that is for the file has it.
                let sheet = sheets.iter().find(|sheet| match &sheet.file {
                    SheetFile::Named(audio) => *audio == library_path,
                    SheetFile::OfSize(of) => size == Some(*of),
                });
                if let Some(sheet) = sheet {
                    // Only the tracks its reading gave: one that starts beyond the end
                    // of the file may still be kept (a favourite), and is not one.
                    let given = lock(&inner.sheets_read)
                        .get(&scan::sheet_key(&sheet.path))
                        .map(|record| record.tracks.clone());
                    let state = lock(&inner.state);
                    let tracks: Vec<TrackId> = sheet
                        .numbers
                        .iter()
                        .filter(|n| given.as_ref().is_none_or(|given| given.contains(n)))
                        .filter_map(|n| state.id_of_path(&cue::track_path(&sheet.path, *n)))
                        .collect();
                    if !tracks.is_empty() {
                        // The file is there (the sheet was found for it): its tracks are
                        // available, like a known file opened again.
                        for &id in &tracks {
                            let unavailable =
                                state.tracks.get(&id).is_some_and(|e| !e.track.available);
                            if unavailable && !revive.contains(&id) {
                                revive.push(id);
                            }
                        }
                        results[slot] = tracks;
                        continue;
                    }
                }
            }
            match fresh_index.get(&library_path) {
                Some(&index) => fresh[index].2.push(slot),
                None => {
                    fresh_index.insert(library_path.clone(), fresh.len());
                    fresh.push((library_path, root_id, vec![slot]));
                }
            }
        }

        // Pass 2: read the new files and store them, one transaction per batch.
        let folder_art: FolderArt = Mutex::new(HashMap::new());
        let mut changed = !revive.is_empty();
        inner.revive(&revive);
        for batch in fresh.chunks(BATCH) {
            let mut files = Vec::with_capacity(batch.len());
            let mut slots: Vec<&[usize]> = Vec::with_capacity(batch.len());
            for (path, root_id, waiting) in batch {
                let Some(meta) = fs::metadata(path).ok().filter(|m| m.is_file()) else {
                    continue;
                };
                let Ok(mut file) =
                    scan::read_file(inner, path, meta.len(), scan::mtime_ns(&meta), &folder_art)
                else {
                    continue;
                };
                // A file the folder scan would not visit (inside a hidden directory)
                // stays an individually registered file; otherwise the scanner would
                // never confirm it.
                file.root_id = root_id.filter(|id| {
                    lock(&inner.state)
                        .root(*id)
                        .is_some_and(|root| scan::is_walkable(&root.path, path))
                });
                files.push(file);
                slots.push(waiting);
            }
            let committed = inner.commit_scanned(files, &[], None, None);
            for ((id, _), waiting) in committed.iter().zip(slots) {
                for &slot in waiting {
                    results[slot] = vec![*id];
                }
                changed = true;
            }
        }
        // The tracks of sheets: each sheet read once, the tracks asked for stored.
        for (sheet_path, root_id, wanted) in fresh_sheets {
            let Ok(sheet_meta) = fs::metadata(&sheet_path) else {
                continue;
            };
            let Some(audio) =
                cue::read(&sheet_path).and_then(|sheet| cue::audio_of(&sheet_path, &sheet))
            else {
                continue;
            };
            let Some(audio_meta) = fs::metadata(&audio).ok().filter(|m| m.is_file()) else {
                continue;
            };
            let (size, audio_mtime) = (audio_meta.len(), scan::mtime_ns(&audio_meta));
            let Ok(read) =
                scan::read_sheet(inner, &sheet_path, &audio, size, audio_mtime, &folder_art)
            else {
                continue;
            };
            let given: Vec<u32> = read
                .iter()
                .filter_map(|file| cue::track_number(&file.path))
                .collect();
            // In a music folder its scan takes the sheet in whole; elsewhere (or where
            // that scan does not go) these tracks are individually registered ones.
            let root_id = root_id.filter(|id| {
                lock(&inner.state)
                    .root(*id)
                    .is_some_and(|root| scan::is_walkable(&root.path, &sheet_path))
            });
            let mut files = Vec::new();
            let mut slots: Vec<Vec<usize>> = Vec::new();
            for mut file in read {
                let waiting: Vec<usize> = cue::track_number(&file.path)
                    .map(|number| {
                        wanted
                            .iter()
                            .filter(|(asked, _)| *asked == number)
                            .map(|(_, slot)| *slot)
                            .collect()
                    })
                    .unwrap_or_default();
                if waiting.is_empty() {
                    continue;
                }
                file.root_id = root_id;
                files.push(file);
                slots.push(waiting);
            }
            let states: Vec<(PathBuf, i64)> =
                files.iter().map(|f| (f.path.clone(), f.mtime_ns)).collect();
            let committed = inner.commit_scanned(files, &[], None, None);
            for ((id, _), waiting) in committed.iter().zip(&slots) {
                for &slot in waiting {
                    results[slot] = vec![*id];
                }
                changed = true;
            }
            // Individually registered: the check of such files goes by this record
            // (see `scan::check_loose_sheet`).
            if root_id.is_none() {
                let (sheet, audio) = (scan::Stamp::of(&sheet_meta), scan::Stamp::of(&audio_meta));
                let record = SheetRecord::new(sheet, audio, given);
                scan::record_sheets_read(
                    inner,
                    vec![(scan::sheet_key(&sheet_path), record, states)],
                );
            }
        }
        if changed {
            inner.publish();
        }
        inner.save_sheet_records();
        inner.save_text_owed();
        results
    }

    /// Removes tracks from the library. Their files are not touched, and are
    /// remembered as removed: scans of their folders pass them by from now on, so the
    /// songs do not come back by themselves (see [`Inner::removed`]). Opening such a
    /// file by hand takes it in again. All of them or none: where the database cannot
    /// be written, every one is still there.
    pub fn remove_tracks(&self, ids: &[TrackId]) -> Result<(), LibraryError> {
        if ids.is_empty() {
            return Ok(());
        }
        let missing_in: HashSet<i64>;
        {
            let mut db = lock(&self.inner.db);
            // (The tracks' lock is not held while the database writes.)
            let tracks: Vec<(TrackId, PathBuf)> = {
                let state = lock(&self.inner.state);
                let gone = |id| state.tracks.get(id).filter(|entry| !entry.track.available);
                missing_in = ids
                    .iter()
                    .filter_map(|id| gone(id)?.track.root_id)
                    .collect();
                ids.iter()
                    .filter_map(|&id| Some((id, state.tracks.get(&id)?.track.path.clone())))
                    .collect()
            };
            db.delete_tracks_remembering(&tracks)?;
            let mut state = lock(&self.inner.state);
            let mut removed = lock(&self.inner.removed);
            for (id, path) in tracks {
                state.remove(id);
                removed.insert(path);
            }
        }
        self.inner.reload_playlists();
        self.inner.publish();
        // The file of a missing song is not passed by, it is not there. A whole scan of
        // its folder forgets it, where it shows that the folder is not merely away: a
        // file put under that name later is then a new one. (The folder watcher scans
        // the one folder that changed, which says nothing of what was removed before.)
        for root in missing_in {
            self.inner
                .scan
                .request_root(&self.inner.counters, root, None);
        }
        Ok(())
    }

    /// How many files are remembered as removed from the library (see
    /// [`Library::remove_tracks`]).
    pub fn removed_count(&self) -> usize {
        lock(&self.inner.removed).len()
    }

    /// Forgets every removal and scans the music folders: the songs that were removed
    /// one by one, and whose files are still there, are in the library again.
    pub fn restore_removed(&self) {
        self.inner.forget_removed(|_| true);
        self.rescan();
    }

    /// The current data of a track (may be newer than the published snapshot).
    /// Up to `count` songs to play after `seed` when the queue has run out (see
    /// [`radio::picks`]), none of them in `exclude`.
    pub fn radio_picks(&self, seed: TrackId, exclude: &[TrackId], count: usize) -> Vec<TrackId> {
        let Some(seed) = self.track(seed) else {
            return Vec::new();
        };
        let snapshot = self.snapshot();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        // A different roll every time: the clock's nanoseconds and the seed.
        let dice = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| u64::from(d.subsec_nanos()))
            ^ (seed.id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        radio::picks(
            &snapshot.tracks,
            &seed,
            &exclude.iter().copied().collect(),
            count,
            now,
            dice,
        )
    }

    /// A count that grows whenever tracks leave the library (removed by the user,
    /// their folder removed, their files gone). Most notifications are about other
    /// things (scan and measuring progress, tags, play counts); comparing this tells
    /// whether anything that refers to tracks by id has to be checked again.
    pub fn removals(&self) -> u64 {
        lock(&self.inner.state).removals
    }

    pub fn track(&self, id: TrackId) -> Option<Arc<Track>> {
        if Library::is_remote(id) {
            return self.remote_track(id);
        }
        lock(&self.inner.state)
            .tracks
            .get(&id)
            .map(|e| Arc::clone(&e.track))
    }

    /// Marks or unmarks tracks as favourites. On an error nothing changed.
    /// Sets the listener's rating of the tracks: 1 to 5 stars, 0 for none. Kept in the
    /// app's database; the files are not touched.
    pub fn set_rating(&self, ids: &[TrackId], rating: u8) -> Result<(), LibraryError> {
        let rating = rating.min(5);
        let changed: Vec<TrackId> = {
            let mut db = lock(&self.inner.db);
            let mut state = lock(&self.inner.state);
            let changed: Vec<TrackId> = ids
                .iter()
                .copied()
                .filter(|id| {
                    state
                        .tracks
                        .get(id)
                        .is_some_and(|e| e.track.rating != rating)
                })
                .collect();
            db.set_rating(&changed, rating)?;
            for &id in &changed {
                state.update(id, |t| t.rating = rating);
            }
            changed
        };
        self.inner.publish_patch(&changed);
        Ok(())
    }

    pub fn set_favorite(&self, ids: &[TrackId], favorite: bool) -> Result<(), LibraryError> {
        let changed: Vec<TrackId> = {
            let mut db = lock(&self.inner.db);
            let ids: Vec<TrackId> = {
                let state = lock(&self.inner.state);
                ids.iter()
                    .copied()
                    .filter(|id| {
                        state
                            .tracks
                            .get(id)
                            .is_some_and(|e| e.track.favorite != favorite)
                    })
                    .collect()
            };
            db.set_favorite(&ids, favorite)?;
            let mut state = lock(&self.inner.state);
            for &id in &ids {
                state.update(id, |t| t.favorite = favorite);
            }
            ids
        };
        self.inner.publish_patch(&changed);
        Ok(())
    }

    // ---- measured loudness -----------------------------------------------------------

    /// Starts measuring the loudness of the tracks whose files have no ReplayGain tags,
    /// in the background. The results are kept in the app's database; the files are
    /// only read. Returns false if a run is in progress already.
    pub fn measure_loudness(&self) -> bool {
        loudness::start(&self.inner)
    }

    /// Stops the run after the files that are being read; what was stored stays.
    pub fn cancel_loudness(&self) {
        self.inner.loudness.cancel();
    }

    pub fn loudness_status(&self) -> LoudnessStatus {
        self.inner.loudness.status()
    }

    /// Forgets everything that was measured (not while a run is in progress).
    pub fn forget_loudness(&self) {
        if !self.inner.loudness.status().running {
            self.inner.forget_loudness();
        }
    }

    /// Blocks until no measuring run is in progress. Returns false if `timeout`
    /// elapsed first. Not for the UI thread; meant for tools and tests.
    pub fn wait_for_loudness(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while self.inner.loudness.status().running {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    // ---- file check ------------------------------------------------------------------

    /// Starts checking the files that have no result yet for their current state:
    /// integrity, dynamic range, true peak (see `audio::check`). The files are only
    /// read. Returns false if a run is in progress already.
    pub fn check_files(&self) -> bool {
        check::start(&self.inner)
    }

    /// Stops the run after the files that are being read; what was stored stays.
    pub fn cancel_check(&self) {
        self.inner.checks.cancel();
    }

    pub fn check_status(&self) -> CheckStatus {
        self.inner.checks.status()
    }

    /// Forgets every check result (not while a run is in progress).
    pub fn forget_checks(&self) {
        if !self.inner.checks.status().running {
            self.inner.forget_checks();
        }
    }

    /// Blocks until no check run is in progress. False if `timeout` elapsed first. Not
    /// for the UI thread.
    pub fn wait_for_checks(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while self.inner.checks.status().running {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// The track that what is said of track `id` is written for: itself, or, where
    /// its row was taken into another in this run, that one. The player names a song
    /// by the id it began to play it under for as long as it plays, and a scan may
    /// take that row into another meanwhile (the file found moved, the same file in
    /// another folder): what it says of the song then (a play, where it was left
    /// off) is the song's still. Asked while the database is held: rows are taken
    /// into others, and noted as taken, under it.
    fn written_as(&self, id: TrackId) -> TrackId {
        if lock(&self.inner.state).tracks.contains_key(&id) {
            return id;
        }
        self.merged_into(id).unwrap_or(id)
    }

    /// Records that a track was played: adds a history row and updates its play count
    /// and last-played time. A track whose row was taken into another in this run is
    /// played as that one (see `written_as`).
    pub fn record_play(&self, id: TrackId) {
        if let Err(err) = self.try_record_play(id, unix_now()) {
            tracing::warn!(%err, "could not record play");
        }
    }

    /// [`Library::record_play`] of a song that was heard at `at` (Unix seconds),
    /// telling when it could not be written: nothing of the play was then, and it can
    /// be told again later.
    pub fn try_record_play(&self, id: TrackId, at: i64) -> Result<(), LibraryError> {
        let played = {
            let mut db = lock(&self.inner.db);
            let played = self.written_as(id);
            let row = match db.record_play_row(played, at) {
                Ok(Some(row)) => row,
                Ok(None) => return Ok(()),
                Err(err) => {
                    // (What is told of how long it was heard is not put on another.)
                    lock(&self.inner.counted_plays).remove(&id);
                    return Err(err.into());
                }
            };
            {
                // (Under the id the play was told by: how long it was listened to is
                // told by the same.)
                let mut counted = lock(&self.inner.counted_plays);
                if counted.len() >= COUNTED_PLAYS_KEPT {
                    counted.clear();
                }
                counted.insert(id, row);
            }
            lock(&self.inner.state).update(played, |t| {
                t.play_count = t.play_count.saturating_add(1);
                t.last_played_at = Some(at);
            });
            let mut recent = lock(&self.inner.recent_plays);
            recent.retain(|earlier| *earlier != played);
            recent.insert(0, played);
            recent.truncate(RECENT_PLAYS_KEPT);
            played
        };
        self.inner.publish_patch(&[played]);
        Ok(())
    }

    /// Notes how long the play that was counted last for a track has been listened to
    /// (see `model::Play` and the player's `PlayerHost::record_listened`).
    pub fn record_listened(&self, id: TrackId, listened_ms: u64) {
        if let Err(err) = self.try_record_listened(id, listened_ms) {
            tracing::warn!(%err, "could not note how long a play was listened to");
        }
    }

    /// [`Library::record_listened`], telling when it could not be written.
    pub fn try_record_listened(&self, id: TrackId, listened_ms: u64) -> Result<(), LibraryError> {
        // The play that was counted last for the track in this run: not another one
        // of it (an earlier play, when this one could not be written).
        let Some(row) = lock(&self.inner.counted_plays).get(&id).copied() else {
            return Ok(());
        };
        lock(&self.inner.db).set_listened_row(row, listened_ms)?;
        Ok(())
    }

    /// Every counted play at or after `since` (Unix seconds), oldest first. Blocking;
    /// not for the UI thread.
    pub fn plays_since(&self, since: i64) -> Vec<crate::model::Play> {
        lock(&self.inner.db)
            .plays_since(since)
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not read play history");
                Vec::new()
            })
    }

    /// Recently played tracks, most recent first, each track once.
    pub fn recent_plays(&self, limit: usize) -> Vec<TrackId> {
        // From memory (see `Inner::recent_plays`): no waiting for the database.
        let recent = lock(&self.inner.recent_plays).clone();
        let state = lock(&self.inner.state);
        recent
            .into_iter()
            .filter(|id| state.tracks.contains_key(id))
            .take(limit)
            .collect()
    }

    // ---- playlists -----------------------------------------------------------------

    pub fn playlists(&self) -> Vec<PlaylistInfo> {
        lock(&self.inner.playlists)
            .iter()
            .map(|p| PlaylistInfo {
                id: p.id,
                name: p.name.clone(),
                item_count: p.items.len(),
            })
            .collect()
    }

    /// Creates a playlist. The name is trimmed; duplicates are allowed.
    pub fn create_playlist(&self, name: &str) -> Result<i64, LibraryError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::InvalidName);
        }
        let id = lock(&self.inner.db).create_playlist(name, unix_now())?;
        self.playlists_changed();
        Ok(id)
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> Result<(), LibraryError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::InvalidName);
        }
        if !lock(&self.inner.db).rename_playlist(id, name)? {
            return Err(LibraryError::NotFound);
        }
        self.playlists_changed();
        Ok(())
    }

    pub fn delete_playlist(&self, id: i64) -> Result<(), LibraryError> {
        if !lock(&self.inner.db).delete_playlist(id)? {
            return Err(LibraryError::NotFound);
        }
        self.playlists_changed();
        Ok(())
    }

    /// Items of a playlist in order (empty if the playlist does not exist).
    pub fn playlist_items(&self, id: i64) -> Vec<PlaylistItem> {
        lock(&self.inner.playlists)
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.items.clone())
            .unwrap_or_default()
    }

    /// Appends tracks in the given order. Ids of tracks that no longer exist are skipped.
    pub fn add_to_playlist(&self, id: i64, tracks: &[TrackId]) -> Result<(), LibraryError> {
        {
            let mut db = lock(&self.inner.db);
            if !db.playlist_exists(id)? {
                return Err(LibraryError::NotFound);
            }
            db.append_playlist_items(id, tracks)?;
        }
        self.playlists_changed();
        Ok(())
    }

    /// Creates a playlist with the given tracks in it, in one transaction (a failure
    /// leaves no empty playlist behind). The name is trimmed.
    pub fn create_playlist_with(
        &self,
        name: &str,
        tracks: &[TrackId],
    ) -> Result<i64, LibraryError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(LibraryError::InvalidName);
        }
        let (id, _) = lock(&self.inner.db).create_playlist_with_items(name, unix_now(), tracks)?;
        self.playlists_changed();
        Ok(id)
    }

    /// Gives a playlist exactly these tracks, in this order (undo of a removal). One
    /// transaction: if it fails, the playlist keeps what it had.
    pub fn replace_playlist_items(&self, id: i64, tracks: &[TrackId]) -> Result<(), LibraryError> {
        if !lock(&self.inner.db).replace_playlist_items(id, tracks)? {
            return Err(LibraryError::NotFound);
        }
        self.playlists_changed();
        Ok(())
    }

    pub fn remove_playlist_items(&self, id: i64, item_ids: &[i64]) -> Result<(), LibraryError> {
        {
            let mut db = lock(&self.inner.db);
            if !db.playlist_exists(id)? {
                return Err(LibraryError::NotFound);
            }
            db.remove_playlist_items(id, item_ids)?;
        }
        self.playlists_changed();
        Ok(())
    }

    /// Moves the given items, keeping their relative order, so that they start at
    /// `to_index` of the list with those items removed (clamped to its length).
    pub fn move_playlist_items(
        &self,
        id: i64,
        item_ids: &[i64],
        to_index: usize,
    ) -> Result<(), LibraryError> {
        {
            let mut db = lock(&self.inner.db);
            if !db.playlist_exists(id)? {
                return Err(LibraryError::NotFound);
            }
            let current: Vec<i64> = db
                .all_playlist_items()?
                .into_iter()
                .filter(|(playlist_id, _, _)| *playlist_id == id)
                .map(|(_, item_id, _)| item_id)
                .collect();
            let selected: HashSet<i64> = item_ids.iter().copied().collect();
            let (moved, mut rest): (Vec<i64>, Vec<i64>) =
                current.iter().partition(|item| selected.contains(*item));
            if moved.is_empty() {
                return Ok(());
            }
            let at = to_index.min(rest.len());
            rest.splice(at..at, moved);
            if rest != current {
                db.set_playlist_order(id, &rest)?;
            }
        }
        self.playlists_changed();
        Ok(())
    }

    fn playlists_changed(&self) {
        if self.inner.reload_playlists() {
            self.inner.notify();
        }
    }

    /// Writes a playlist as extended M3U (UTF-8, absolute paths). Returns the number of
    /// entries written.
    pub fn export_m3u8(&self, id: i64, dest: &Path) -> Result<usize, LibraryError> {
        let items = lock(&self.inner.playlists)
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.items.clone())
            .ok_or(LibraryError::NotFound)?;
        let tracks: Vec<Arc<Track>> = {
            let state = lock(&self.inner.state);
            items
                .iter()
                .filter_map(|item| state.tracks.get(&item.track_id))
                .map(|e| Arc::clone(&e.track))
                .collect()
        };
        let (text, count) = m3u::render(tracks.iter().map(|t| &**t));
        write_chosen(dest, text.as_bytes())?;
        Ok(count)
    }

    /// Creates a playlist named after the file from an M3U/M3U8 file. Entries that exist
    /// on disk but are not in the library are imported like [`Library::import_files`];
    /// entries that cannot be found are reported in `missing`. Blocking.
    pub fn import_m3u8(&self, src: &Path) -> Result<M3uImport, LibraryError> {
        let bytes = read_playlist_file(src)?;
        let src = std::path::absolute(src)?;
        let base = src.parent().unwrap_or(Path::new("/"));
        let m3u::Parsed { entries, cut_short } = m3u::parse_telling(&m3u::decode(&bytes), base);
        let stopped_at = cut_short.then_some(entries.len());
        let name = src
            .file_stem()
            .map(|stem| stem.to_string_lossy().trim().to_string())
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| "Playlist".to_string());

        // First pass: entries the library already knows, by exact path or by a path that
        // differs only in Unicode normalisation (NFC playlist vs NFD file name).
        let mut resolved: Vec<Vec<TrackId>> = {
            let state = lock(&self.inner.state);
            let mut by_nfc: Option<HashMap<String, TrackId>> = None;
            entries
                .iter()
                .map(|entry| {
                    let path = entry.path.as_ref()?;
                    if let Some(id) = state.id_of_path(path) {
                        return Some(id);
                    }
                    let by_nfc = by_nfc.get_or_insert_with(|| {
                        state
                            .by_path
                            .iter()
                            .map(|(p, &id)| (p.to_string_lossy().nfc().collect(), id))
                            .collect()
                    });
                    let key: String = path.to_string_lossy().nfc().collect();
                    by_nfc.get(&key).copied()
                })
                .map(|id| id.into_iter().collect())
                .collect()
        };
        // Second pass: entries known under another spelling of their path, and files
        // that exist but are new to the library (read and stored in batches).
        let unknown: Vec<(usize, PathBuf)> = entries
            .iter()
            .enumerate()
            .filter(|(i, _)| resolved[*i].is_empty())
            .filter_map(|(i, entry)| Some((i, entry.path.clone()?)))
            .collect();
        let unknown_paths: Vec<PathBuf> = unknown.iter().map(|(_, p)| p.clone()).collect();
        // (An entry naming a CUE sheet's audio file stands for the sheet's tracks.)
        for ((i, _), ids) in unknown.iter().zip(self.import_paths(&unknown_paths)) {
            resolved[*i] = ids;
        }

        let matched: Vec<TrackId> = resolved.iter().flatten().copied().collect();
        let missing: Vec<String> = entries
            .iter()
            .zip(&resolved)
            .filter(|(_, ids)| ids.is_empty())
            .map(|(entry, _)| entry.raw.clone())
            .collect();

        // The playlist and its entries are written together or not at all.
        let (playlist_id, added) =
            lock(&self.inner.db).create_playlist_with_items(&name, unix_now(), &matched)?;
        self.playlists_changed();
        tracing::info!(
            matched = added,
            missing = missing.len(),
            "playlist imported"
        );
        Ok(M3uImport {
            playlist_id,
            name,
            matched: added,
            missing,
            stopped_at,
        })
    }

    /// Takes over what Apple Music knew from its library export (see `apple`): play
    /// counts, last plays, dates added, loved songs as favourites, and the user's
    /// playlists. Songs are matched by their file (also when the path differs only in
    /// Unicode normalisation); songs not in the library are counted, not added. Counts
    /// are merged, not added up: importing twice changes nothing more. Blocking.
    pub fn import_apple_music(&self, file: &Path) -> Result<AppleImport, LibraryError> {
        self.import_apple_music_from(file, false)
    }

    /// [`Self::import_apple_music`] for a library whose files may lie elsewhere than
    /// the export says. With `elsewhere`, a song that is not found at its place is
    /// looked for by the end of its path (the folders it lies in and its name, see
    /// [`apple::match_by_tail`]): on a phone the music is a copy of what the export,
    /// made on a computer, describes.
    pub fn import_apple_music_from(
        &self,
        file: &Path,
        elsewhere: bool,
    ) -> Result<AppleImport, LibraryError> {
        let not_export = || {
            LibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not an Apple Music library export",
            ))
        };
        let bytes = crate::storage::files::read_bounded(file, apple::MAX_FILE_BYTES)?
            .ok_or_else(not_export)?;
        let export = apple::parse(&String::from_utf8_lossy(&bytes)).ok_or_else(not_export)?;
        drop(bytes);

        // The export's songs that are in the library, by the export's id.
        let found: HashMap<i64, TrackId> = {
            let state = lock(&self.inner.state);
            let by_nfc: HashMap<String, TrackId> = state
                .by_path
                .iter()
                .map(|(p, &id)| (p.to_string_lossy().nfc().collect(), id))
                .collect();
            let mut found: HashMap<i64, TrackId> = export
                .tracks
                .iter()
                .filter_map(|t| {
                    let id = state.id_of_path(&t.path).or_else(|| {
                        let key: String = t.path.to_string_lossy().nfc().collect();
                        by_nfc.get(&key).copied()
                    })?;
                    Some((t.id, id))
                })
                .collect();
            if elsewhere {
                let taken: HashSet<TrackId> = found.values().copied().collect();
                let theirs: Vec<(i64, &Path)> = export
                    .tracks
                    .iter()
                    .filter(|t| !found.contains_key(&t.id))
                    .map(|t| (t.id, t.path.as_path()))
                    .collect();
                let ours: Vec<(TrackId, &Path)> = state
                    .by_path
                    .iter()
                    .filter(|(_, id)| !taken.contains(id))
                    .map(|(path, &id)| (id, path.as_path()))
                    .collect();
                found.extend(apple::match_by_tail(&theirs, &ours));
            }
            found
        };
        let rows: Vec<crate::storage::db::ListeningRow> = export
            .tracks
            .iter()
            .filter_map(|t| {
                let id = *found.get(&t.id)?;
                Some((id, t.play_count, t.last_played, t.added, t.loved, t.rating))
            })
            .collect();
        let playlists: Vec<ListIn> = export
            .playlists
            .iter()
            .map(|playlist| ListIn {
                name: playlist.name.clone(),
                places: playlist
                    .items
                    .iter()
                    .filter_map(|item| found.get(item).copied().map(Place::Song))
                    .collect(),
                // (The export's lists without songs are left out when it is read.)
                empty_there: false,
            })
            .collect();
        let made = self
            .take_over(
                Brought {
                    rows: &rows,
                    ..Brought::default()
                },
                &playlists,
                "Apple Music",
            )?
            .playlists;
        let matched = found.len();
        tracing::info!(matched, playlists = made, "Apple Music library imported");
        Ok(AppleImport {
            matched,
            unmatched: export.tracks.len() - matched,
            playlists: made,
        })
    }

    /// Takes in what another record knows of the library's songs (another player's
    /// library export, the app's own library data from another device), all of it in
    /// one database transaction (`Db::take_over`): if any of it cannot be written,
    /// none of it is in, and what the app shows is as it was. The listening rows are
    /// merged, not added up (see `Db::merge_listening`). The playlists are made, each
    /// with its songs: one that is here already (same name, same songs: an earlier
    /// import; see `ListIn::is`) is not made again, one without a song that is here is
    /// left out unless it was empty in the record too, and a name taken by another list
    /// gets `mark` behind it. Which lists are here is asked of the database inside that
    /// transaction, not of what the app remembers. `plays` are the plays the record
    /// remembers one by one (`Db::merge_plays`). Returns how many playlists were made.
    fn take_over(
        &self,
        brought: Brought<'_>,
        playlists: &[ListIn<'_>],
        mark: &str,
    ) -> Result<TakenIn, LibraryError> {
        let lists = |mut existing: Vec<(String, Vec<TrackId>)>| {
            let known = existing.len();
            // (This runs while the database is held, for a record that may be a
            // damaged file with thousands of lists of one name: the names that are
            // taken are looked up, not walked through for every list and every mark
            // that is tried, and the marks of a name are counted on from where the
            // last one of that name stopped.)
            let mut taken: HashSet<String> =
                existing.iter().map(|(name, _)| name.clone()).collect();
            let mut marks_tried: HashMap<&str, u32> = HashMap::new();
            for list in playlists {
                let (name, tracks) = (&list.name, list.tracks());
                if tracks.is_empty() && !list.empty_there {
                    continue;
                }
                // The list is here already, under its name or one marked as below:
                // passed over. (A name the listener gave, "Drive (Live)" beside "Drive",
                // is another list, whatever its songs.)
                if existing
                    .iter()
                    .any(|(known, items)| is_marked_name(known, name, mark) && list.is(items))
                {
                    continue;
                }
                // A name that stands for another list here gets a mark, and where that
                // one is taken too, the next ("Drive (2)", "Drive (3)").
                let name = if !taken.contains(name) {
                    name.clone()
                } else {
                    // (A mark that is a number counts on; one that is a word gets a
                    // number behind it.)
                    let counted = mark.parse::<u32>().ok();
                    let first = counted.unwrap_or(1);
                    let marked_with = |number: u32| {
                        if number == first {
                            format!("{name} ({mark})")
                        } else if counted.is_some() {
                            format!("{name} ({number})")
                        } else {
                            format!("{name} ({mark} {number})")
                        }
                    };
                    // (Names are only added here, so what was taken up to the mark
                    // that was given last for this name is taken still.)
                    let mut number = marks_tried.get(name.as_str()).copied().unwrap_or(first);
                    let mut marked = marked_with(number);
                    while taken.contains(&marked) {
                        number += 1;
                        marked = marked_with(number);
                    }
                    marks_tried.insert(name.as_str(), number);
                    marked
                };
                taken.insert(name.clone());
                existing.push((name, tracks));
            }
            existing.split_off(known)
        };
        let taken = {
            let mut db = lock(&self.inner.db);
            // What is corrected of the songs here stays; the record fills up what is
            // not. (Read while the database is held: nobody corrects a song between
            // this and the writing.)
            let corrections: Vec<(TrackId, Correction)> = {
                let state = lock(&self.inner.state);
                (brought.corrections.iter())
                    .filter_map(|(id, theirs)| {
                        let file = state.tracks.get(id)?.as_file();
                        let before = state.correction(*id).cloned().unwrap_or_default();
                        let after = before.or(theirs).beyond(&FileText::of(&file));
                        (before != after).then_some((*id, after))
                    })
                    .collect()
            };
            let done = db.take_over(
                Brought {
                    corrections: &corrections,
                    ..brought
                },
                unix_now(),
                lists,
            )?;
            // It is in the database: now what the app shows follows.
            let mut state = lock(&self.inner.state);
            for &(id, plays, last, added, loved, rating) in brought.rows {
                state.update(id, |t| {
                    if t.rating == 0 {
                        t.rating = rating.min(5);
                    }
                    t.play_count = t.play_count.max(plays);
                    if let Some(last) = last
                        && t.last_played_at.is_none_or(|at| last > at)
                    {
                        t.last_played_at = Some(last);
                    }
                    if let Some(added) = added
                        && added < t.added_at
                    {
                        t.added_at = added;
                    }
                    t.favorite |= loved;
                });
            }
            drop(state);
            let album_keys_changed =
                self.lay_corrections(&mut db, &corrections, &done.compilations);
            if done.plays > 0 {
                self.inner.reload_recent_plays(&db);
            }
            lock(&self.inner.places_brought).extend(&done.places);
            TakenIn {
                playlists: done.playlists,
                corrected: corrections.len(),
                places: done.places.len(),
                album_keys_changed,
            }
        };
        if taken.corrected > 0 {
            self.inner.publish();
        } else {
            let changed: Vec<TrackId> = brought.rows.iter().map(|r| r.0).collect();
            self.inner.publish_patch(&changed);
        }
        if taken.playlists > 0 {
            self.playlists_changed();
        }
        Ok(taken)
    }

    /// The places left off in songs that came in with library data since this was last
    /// asked: they are in the database, and the player's host, which reads the places
    /// from there once, is told of them this way.
    pub fn take_places_brought(&self) -> Vec<crate::storage::db::PlaceRow> {
        std::mem::take(&mut *lock(&self.inner.places_brought))
    }

    // ---- session persistence for the playback module -------------------------------

    /// The value saved under `key`: `Ok(None)` where there is none, an error where
    /// the database could not be asked. The two are told apart for whoever would
    /// write something new in the place of a value that is only out of reach (the
    /// playback session, see `LibraryHost::load_session`).
    pub fn kv_read(&self, key: &str) -> Result<Option<String>, LibraryError> {
        Ok(lock(&self.inner.db).kv_get(key)?)
    }

    /// [`Self::kv_read`], with a value that could not be read taken for none.
    pub fn kv_get(&self, key: &str) -> Option<String> {
        self.kv_read(key).unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read a saved value");
            None
        })
    }

    pub fn kv_set(&self, key: &str, value: &str) {
        if let Err(err) = lock(&self.inner.db).kv_set(key, value) {
            tracing::warn!(%err, "could not save a value");
        }
    }

    /// Saves the playback session in one transaction: the play queue as
    /// `(queue item id, track id)` pairs in order, when given, and the rest of the
    /// session as values under their keys. Returns false if nothing could be saved
    /// (then nothing was: the stored session is still the previous one, whole).
    pub fn save_session(&self, queue: Option<&[(u64, TrackId)]>, values: &[(&str, &str)]) -> bool {
        match lock(&self.inner.db).save_session(queue, values) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(%err, "could not save the playback session");
                false
            }
        }
    }

    /// The same, leaving it to the caller to say that it failed (and how often).
    pub fn save_session_quietly(
        &self,
        queue: Option<&[(u64, TrackId)]>,
        values: &[(&str, &str)],
    ) -> bool {
        match lock(&self.inner.db).save_session(queue, values) {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(%err, "could not save the playback session");
                false
            }
        }
    }

    /// Where the user left off in a track, if that was remembered.
    pub fn resume_point(&self, track: TrackId) -> Option<u64> {
        lock(&self.inner.db)
            .resume_point(track)
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not read a resume point");
                None
            })
    }

    /// The track `id` was taken into in this run, if it was (and that one's, if it
    /// went on into another).
    pub fn merged_into(&self, id: TrackId) -> Option<TrackId> {
        let merged = lock(&self.inner.merged);
        let mut at = *merged.get(&id)?;
        for _ in 0..8 {
            match merged.get(&at) {
                Some(next) => at = *next,
                None => break,
            }
        }
        Some(at)
    }

    /// Every remembered place in a track with the moment it was saved (Unix
    /// seconds), `(position, saved at)`: read once by the player's host, which keeps
    /// them and has to tell which of two is the later where two rows become one
    /// (the database keeps that one).
    pub fn resume_points_dated(&self) -> std::collections::HashMap<TrackId, (u64, i64)> {
        lock(&self.inner.db)
            .resume_points_dated()
            .map(|points| points.into_iter().collect())
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not read the resume points");
                std::collections::HashMap::new()
            })
    }

    /// The database held, as a long write holds it (tests of what must not wait
    /// for it).
    #[cfg(test)]
    pub(crate) fn hold_database(&self) -> std::sync::MutexGuard<'_, crate::storage::db::Db> {
        lock(&self.inner.db)
    }

    /// Remembers where the user left off in a track, or forgets it (`None`). A track
    /// whose row was taken into another in this run is that one (see `written_as`):
    /// the place went over with the row, and is kept or forgotten where it is now.
    pub fn set_resume_point(&self, track: TrackId, position_ms: Option<u64>) {
        if let Err(err) = self.try_set_resume_point(track, position_ms, unix_now()) {
            tracing::warn!(%err, "could not save a resume point");
        }
    }

    /// [`Library::set_resume_point`] of a place that was left off at `at` (Unix
    /// seconds), telling when it could not be written.
    pub fn try_set_resume_point(
        &self,
        track: TrackId,
        position_ms: Option<u64>,
        at: i64,
    ) -> Result<(), LibraryError> {
        let db = lock(&self.inner.db);
        let track = self.written_as(track);
        db.set_resume_point(track, position_ms, at)?;
        Ok(())
    }

    /// The saved play queue (entries whose track no longer exists are dropped), or
    /// that it could not be read, which is not an empty queue (see
    /// [`Self::kv_read`]).
    pub fn read_queue(&self) -> Result<Vec<(u64, TrackId)>, LibraryError> {
        Ok(lock(&self.inner.db).load_queue()?)
    }

    /// [`Self::read_queue`], with a queue that could not be read taken for an empty
    /// one.
    pub fn load_queue(&self) -> Vec<(u64, TrackId)> {
        self.read_queue().unwrap_or_else(|err| {
            tracing::warn!(%err, "could not load the queue");
            Vec::new()
        })
    }

    // ---- artwork -------------------------------------------------------------------

    /// Path of the cached cover JPEG for an artwork id (it may not exist), for what
    /// reads the file by itself: the system's display of what is playing, a widget.
    /// While a cover made by a version before pictures were turned upright has not
    /// been made again, this is that cover's file; it then stays where it is when
    /// the cover is made again, until [`Library::art_told`] has seen the player
    /// tell other covers.
    pub fn art_path(&self, art_id: &str) -> PathBuf {
        self.inner.art.file_to_read(art_id)
    }

    /// The player has told the system what it plays, with the cover file `path`
    /// (from [`Library::art_path`]; `None`: without a cover). Cover files that were
    /// handed out before and that nothing reads any more are let go.
    pub fn art_told(&self, path: Option<&Path>) {
        self.inner.art.told(path);
    }

    /// Decodes the cached cover and scales it down to at most `max_px` on its longest
    /// edge. Blocking; call from a worker thread. Returns `None` if there is no usable
    /// cache file — if it was evicted it is regenerated in the background; when it is
    /// available again [`Library::art_generation`] increases and the notifier is called.
    /// (The same for a cover that is to be made again first, see inside.)
    pub fn load_art_rgba(&self, art_id: &str, max_px: u32) -> Option<ArtImage> {
        // A cover made before pictures were turned upright (see `library::art`) may
        // lie on its side: it is made again before it is shown, in the same way as
        // one that is missing. Once that has been tried and could not be done
        // (nothing is at hand to make it from: it is the cover of a server's track,
        // or the disk of its songs is away), it is shown as it is rather than not at
        // all.
        if self.inner.art.made_before(art_id) && self.inner.request_art(art_id) {
            return None;
        }
        if let Some(image) = self.inner.art.load_rgba(art_id, max_px) {
            return Some(image);
        }
        // (A file that was there but could not be decoded has been discarded by the
        // attempt, so that it can be rebuilt.)
        self.inner.request_art(art_id);
        None
    }

    /// Increases whenever a cover that [`Library::load_art_rgba`] could not deliver has
    /// been regenerated (or can be given after all, as it was made before). A caller
    /// that got `None` can retry after this changed.
    pub fn art_generation(&self) -> u64 {
        self.inner.art_generation.load(Ordering::Acquire)
    }

    /// Changes how often the snapshot is rebuilt while a scan is running (default
    /// 500 ms). Lets tests observe progressive publishing deterministically.
    #[doc(hidden)]
    pub fn debug_set_publish_interval(&self, interval: Duration) {
        let millis = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX);
        self.inner
            .publish_interval_ms
            .store(millis, Ordering::Relaxed);
    }

    /// Scans only `dirs` of the music folder they are in, as the folder watcher does
    /// when files in them change (lets tests take that path without waiting for the
    /// watcher). Folders that are in no music folder are ignored.
    #[doc(hidden)]
    pub fn debug_rescan_dirs(&self, dirs: &[PathBuf]) {
        // (In the order of the folders, so that a test does the same every time.)
        let mut by_root = BTreeMap::<i64, BTreeSet<PathBuf>>::new();
        {
            let state = lock(&self.inner.state);
            for dir in dirs {
                if let Some(root) = state.root_containing(dir) {
                    by_root.entry(root.id).or_default().insert(dir.clone());
                }
            }
        }
        for (root_id, dirs) in by_root {
            self.inner
                .scan
                .request_root(&self.inner.counters, root_id, Some(dirs));
        }
    }

    /// Makes scans take the directory `dir` for one that cannot be read (as with an
    /// I/O error: a disk or a share in trouble, which makes a scan that concludes
    /// nothing from what it did not see), or for what it is again. Lets tests have
    /// such a scan, which no disk gives on demand.
    #[doc(hidden)]
    pub fn debug_fail_reading(&self, dir: &Path, fail: bool) {
        let mut failing = lock(&self.inner.fail_reading);
        if fail {
            failing.insert(dir.to_path_buf());
        } else {
            failing.remove(dir);
        }
    }

    /// Forgets which files were added in the last minutes (lets tests stand where the
    /// library stands a long time after files were added).
    #[doc(hidden)]
    pub fn debug_forget_recently_added(&self) {
        lock(&self.inner.recently_added).clear();
    }

    /// Number of files whose tags were read since the library was opened (lets tests
    /// verify that unchanged files are not read again).
    #[doc(hidden)]
    pub fn debug_tag_reads(&self) -> u64 {
        self.inner.tag_reads.load(Ordering::Relaxed)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ReplayGainTags;

    #[test]
    fn only_the_apps_own_marks_name_a_list_that_came_in() {
        // What the app writes where a name is taken.
        assert!(is_marked_name("Drive", "Drive", "2"));
        assert!(is_marked_name("Drive (2)", "Drive", "2"));
        assert!(is_marked_name("Drive (17)", "Drive", "2"));
        assert!(is_marked_name(
            "Drive (Apple Music)",
            "Drive",
            "Apple Music"
        ));
        assert!(is_marked_name(
            "Drive (Apple Music 3)",
            "Drive",
            "Apple Music"
        ));
        // What the listener writes.
        for own in [
            "Drive (Live)",
            "Drive (1)",
            "Drive (02)",
            "Drive ()",
            "Drive 2",
            "Drive(2)",
        ] {
            assert!(!is_marked_name(own, "Drive", "2"), "{own}");
        }
        assert!(!is_marked_name("Drive (2)", "Drive", "Apple Music"));
        assert!(!is_marked_name("Drive (Apple Music)", "Drive", "2"));
        assert!(!is_marked_name(
            "Drive (Apple Musical)",
            "Drive",
            "Apple Music"
        ));
        assert!(!is_marked_name("Driveway", "Drive", "2"));
    }

    /// Every track that was taken into another in this run stays known as that one,
    /// however many there were: the queue asks after a whole scan has run, and a
    /// music folder that was moved is thousands of tracks taken into others. (Past
    /// 4096 of them all were forgotten at once, and the queue lost its songs.)
    #[test]
    fn a_track_taken_into_another_is_known_however_many_were() {
        let dir = tempfile::tempdir().unwrap();
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        for from in 1..=5_000 {
            note_merged(&library.inner, from, from + 10_000);
        }
        assert_eq!(library.merged_into(1), Some(10_001));
        assert_eq!(library.merged_into(4_096), Some(14_096));
        assert_eq!(library.merged_into(5_000), Some(15_000));
        assert_eq!(library.merged_into(5_001), None);
        // One that went on into another.
        note_merged(&library.inner, 10_001, 20_000);
        assert_eq!(library.merged_into(1), Some(20_000));
    }

    /// A library in a temporary directory with one scanned, untagged WAV file named
    /// `old name.wav`.
    fn library_with_one_track() -> (tempfile::TempDir, Arc<Library>, TrackId) {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        write_wav(&music.join("old name.wav"));
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        let id = library.snapshot().tracks[0].id;
        (dir, library, id)
    }

    /// Minimal 16-bit mono PCM WAV, a quarter of a second long.
    pub(super) fn write_wav(path: &Path) {
        let data = vec![0u8; 4000];
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        fs::write(path, bytes).unwrap();
    }

    /// A song given another genre (and nothing else) is found by `genre:` under the
    /// new one, not the old, as soon as the rescan is published: the search index
    /// is made anew for it, not kept from before.
    #[test]
    fn a_new_genre_is_searched_for_at_once() {
        let (_dir, library, id) = library_with_one_track();
        let inner = &library.inner;
        let track = library.track(id).unwrap();
        let rescanned = |genre: &str, bump: u64| ScannedFile {
            path: track.path.clone(),
            root_id: track.root_id,
            size: track.file_size + bump,
            mtime_ns: track.mtime_ns + bump as i64,
            tags: tags::FileTags {
                title: track.title.clone(),
                artist: track.artist.clone(),
                album_artist: track.album_artist.clone(),
                album: track.album.clone(),
                compilation: false,
                disc_no: None,
                track_no: None,
                year: None,
                genre: genre.into(),
                credits: Default::default(),
                duration_ms: track.duration_ms,
                codec: "PCM",
                container: "WAV",
                sample_rate: track.sample_rate,
                channels: track.channels,
                bit_depth: track.bit_depth,
                bitrate_kbps: track.bitrate_kbps,
                replaygain: ReplayGainTags::default(),
                picture: None,
            },
            art_id: None,
            art_from_folder: false,
        };
        inner.commit_scanned(vec![rescanned("Rock", 1)], &[], None, None);
        inner.publish();
        assert_eq!(library.snapshot().search("genre:rock").len(), 1);
        inner.commit_scanned(vec![rescanned("Jazz", 2)], &[], None, None);
        inner.publish();
        let snapshot = library.snapshot();
        assert_eq!(snapshot.get(id).unwrap().genre, "Jazz");
        assert_eq!(snapshot.search("genre:jazz").len(), 1, "the new genre");
        assert!(snapshot.search("genre:rock").is_empty(), "not the old one");
    }

    #[test]
    fn stats_patch_never_publishes_unindexed_tag_changes() {
        let (_dir, library, id) = library_with_one_track();
        let inner = &library.inner;
        let track = library.track(id).unwrap();
        assert_eq!(track.title, "old name");

        // A scan batch has been committed but not published yet: the file was retagged.
        let retagged = ScannedFile {
            path: track.path.clone(),
            root_id: track.root_id,
            size: track.file_size + 1,
            mtime_ns: track.mtime_ns + 1,
            tags: tags::FileTags {
                title: "new name".into(),
                artist: "someone".into(),
                album_artist: String::new(),
                album: String::new(),
                compilation: false,
                disc_no: None,
                track_no: None,
                year: None,
                genre: String::new(),
                credits: Default::default(),
                duration_ms: track.duration_ms,
                codec: "PCM",
                container: "WAV",
                sample_rate: track.sample_rate,
                channels: track.channels,
                bit_depth: track.bit_depth,
                bitrate_kbps: track.bitrate_kbps,
                replaygain: ReplayGainTags::default(),
                picture: None,
            },
            art_id: None,
            art_from_folder: false,
        };
        assert_eq!(
            inner.commit_scanned(vec![retagged], &[], None, None),
            [(id, false)]
        );
        assert_eq!(library.track(id).unwrap().title, "new name");
        assert_eq!(library.snapshot().get(id).unwrap().title, "old name");

        // The user marks the track as a favourite and plays it in that window. The
        // snapshot shows both, but its track still agrees with its search index.
        library.set_favorite(&[id], true).unwrap();
        library.record_play(id);
        let snapshot = library.snapshot();
        let published = snapshot.get(id).unwrap();
        assert!(published.favorite);
        assert_eq!(published.play_count, 1);
        assert_eq!(published.title, "old name");
        assert_eq!(snapshot.search("old").len(), 1);
        assert!(snapshot.search("new").is_empty());

        // The scan's own publish then brings the new tags and their index together,
        // with the statistics intact.
        inner.publish();
        let snapshot = library.snapshot();
        let published = snapshot.get(id).unwrap();
        assert_eq!(published.title, "new name");
        assert!(published.favorite);
        assert_eq!(published.play_count, 1);
        assert_eq!(snapshot.search("new").len(), 1);
        assert!(snapshot.search("old").is_empty());
    }

    #[test]
    fn stats_patch_reads_the_latest_state_whatever_the_caller_saw() {
        let (_dir, library, id) = library_with_one_track();
        let inner = &library.inner;
        // Two changes land in the state before either caller gets to publish.
        {
            let mut db = lock(&inner.db);
            db.set_favorite(&[id], true).unwrap();
            assert!(db.record_play(id, 77).unwrap());
            let mut state = lock(&inner.state);
            state.update(id, |t| t.favorite = true);
            state.update(id, |t| {
                t.play_count = 1;
                t.last_played_at = Some(77);
            });
        }
        // Whichever publishes first (or last) publishes everything.
        inner.publish_patch(&[id]);
        let after_first = library.snapshot();
        let published = after_first.get(id).unwrap();
        assert!(published.favorite);
        assert_eq!(
            (published.play_count, published.last_played_at),
            (1, Some(77))
        );
        let generation = library.generation();
        inner.publish_patch(&[id]);
        assert_eq!(library.generation(), generation, "nothing left to publish");
        // Unknown ids are ignored.
        inner.publish_patch(&[id + 1000]);
        assert_eq!(library.generation(), generation);
    }

    /// The lists of songs are read for the end of a scan, and the listener adds a song
    /// to one before what was read is in its place: the song is in the list that is
    /// shown afterwards. (The older lists took the place of the newer ones, and the
    /// edit looked undone until the next start.)
    #[test]
    fn an_edit_of_a_playlist_is_not_covered_by_lists_read_before_it() {
        let (_dir, library, id) = library_with_one_track();
        let list = library.create_playlist("Mix").unwrap();
        // (Something to put in place: lists that are as they were are left alone.)
        lock(&library.inner.db).create_playlist("Other", 0).unwrap();

        let (added, edit_done) = channel();
        let edit = Arc::new(Mutex::new(None));
        lock(&library.inner.steps_in).insert("playlists read", {
            let (library, edit) = (Arc::downgrade(&library), Arc::clone(&edit));
            Box::new(move || {
                let library = library.upgrade().unwrap();
                *lock(&edit) = Some(std::thread::spawn(move || {
                    library.add_to_playlist(list, &[id]).unwrap();
                    let _ = added.send(());
                }));
                // Long enough for the edit to be through, if it can be: it is not
                // waited for without end, since it may have to wait for this reading.
                let _ = edit_done.recv_timeout(Duration::from_secs(1));
            })
        });
        library.inner.reload_playlists();
        let edit = lock(&edit).take().expect("the edit came in between");
        edit.join().unwrap();

        assert_eq!(library.playlist_items(list).len(), 1, "the song is shown");
        assert_eq!(library.playlists().len(), 2);
    }

    /// The listener removes a song from the library while a scan is about to write it
    /// (its file was read again): it stays out. (The scan had looked at what was
    /// removed before, and wrote the song back as a new one.) The same for a song in
    /// no music folder, which was opened by itself.
    #[test]
    fn a_song_removed_while_a_scan_writes_it_stays_out() {
        for in_folder in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let music = dir.path().join("music");
            fs::create_dir_all(&music).unwrap();
            let file = music.join("song.wav");
            write_wav(&file);
            let paths = LibraryPaths {
                data_dir: dir.path().join("data"),
                cache_dir: dir.path().join("cache"),
            };
            let (library, _) = Library::open(paths.clone()).unwrap();
            if in_folder {
                library.add_folder(&music).unwrap();
            } else {
                library.import_files(std::slice::from_ref(&file));
            }
            assert!(library.wait_for_scan(Duration::from_secs(30)));
            let id = library.snapshot().tracks[0].id;
            // The file is another one now: the scan reads it again.
            let mut bytes = fs::read(&file).unwrap();
            bytes.extend_from_slice(&[0u8; 2]);
            fs::write(&file, bytes).unwrap();

            lock(&library.inner.steps_in).insert("files to be stored", {
                let library = Arc::downgrade(&library);
                Box::new(move || {
                    let library = library.upgrade().unwrap();
                    library.remove_tracks(&[id]).unwrap();
                    assert!(library.track(id).is_none());
                })
            });
            library.rescan();
            assert!(library.wait_for_scan(Duration::from_secs(30)));
            assert!(
                lock(&library.inner.steps_in).is_empty(),
                "the scan had the song to write"
            );
            assert!(library.snapshot().is_empty(), "in a folder: {in_folder}");
            // Also at the next start, where the database is what is shown.
            library.shutdown();
            drop(library);
            let (library, _) = Library::open(paths).unwrap();
            assert!(library.snapshot().is_empty());
            assert_eq!(library.removed_count(), 1);
        }
    }

    /// A drive that is away when a scan asks for its files, and back when the scan has
    /// come to letting them go: their songs stay as they are. (They were removed, with
    /// their plays, ratings and places in the queue: the files had been found gone,
    /// and the drive was not away.)
    #[test]
    #[cfg(unix)]
    fn a_drive_that_is_back_before_the_scan_ends_keeps_its_songs() {
        for behind_link in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (music, drive) = (dir.path().join("music"), dir.path().join("drive"));
            let away = dir.path().join("away");
            fs::create_dir_all(&music).unwrap();
            fs::create_dir_all(&drive).unwrap();
            write_wav(&drive.join("song.wav"));
            let folder = match behind_link {
                // Part of the collection is on the drive.
                true => {
                    // (Another song: the copy of one that is gone takes its place.)
                    write_wav(&music.join("here.wav"));
                    let mut bytes = fs::read(music.join("here.wav")).unwrap();
                    bytes.extend_from_slice(&[0u8; 64]);
                    fs::write(music.join("here.wav"), bytes).unwrap();
                    std::os::unix::fs::symlink(&drive, music.join("linked")).unwrap();
                    &music
                }
                false => &drive,
            };
            let (library, _) = Library::open(LibraryPaths {
                data_dir: dir.path().join("data"),
                cache_dir: dir.path().join("cache"),
            })
            .unwrap();
            library.add_folder(folder).unwrap();
            assert!(library.wait_for_scan(Duration::from_secs(30)));
            let ids: Vec<TrackId> = library.snapshot().tracks.iter().map(|t| t.id).collect();
            library.set_rating(&ids, 4).unwrap();
            let songs = library.snapshot().tracks.clone();

            fs::rename(&drive, &away).unwrap();
            if !behind_link {
                // The place where the drive was mounted stays, empty.
                fs::create_dir(&drive).unwrap();
            }
            lock(&library.inner.steps_in).insert("missing files found", {
                let (drive, away) = (drive.clone(), away.clone());
                Box::new(move || {
                    let _ = fs::remove_dir(&drive);
                    fs::rename(away, drive).unwrap();
                })
            });
            library.rescan();
            assert!(library.wait_for_scan(Duration::from_secs(30)));
            assert!(lock(&library.inner.steps_in).is_empty());
            assert_eq!(library.snapshot().tracks, songs, "by a link: {behind_link}");
        }
    }

    /// A copy whose file a scan finds under another name while it is being taken out of
    /// the library: it is that file the scans pass over from then on. (The old name was
    /// remembered, and the copy was back with the next scan.)
    #[test]
    fn a_copy_renamed_while_it_is_taken_out_stays_out() {
        let (_dir, music, library) = two_songs();
        let (keep, copy) = (id_of(&library, "keep.wav"), id_of(&library, "copy.wav"));
        lock(&library.inner.steps_in).insert("a copy to be taken out", {
            let library = Arc::downgrade(&library);
            let music = music.clone();
            Box::new(move || {
                let library = library.upgrade().unwrap();
                fs::rename(music.join("copy.wav"), music.join("moved.wav")).unwrap();
                library.rescan();
                assert!(library.wait_for_scan(Duration::from_secs(30)));
                assert_eq!(id_of(&library, "moved.wav"), copy);
            })
        });
        let folded = library.fold_copy(copy, keep).unwrap();
        library.rescan();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        assert_eq!(library.snapshot().len(), 1);

        library.unlink(&folded).unwrap();
        assert_eq!(id_of(&library, "moved.wav"), copy);
        assert_eq!(library.removed_count(), 0);
    }

    /// A missing song whose file a scan finds back while it is being linked to another
    /// is missing no longer: it stays the song it is.
    #[test]
    fn a_song_that_is_back_while_it_is_linked_stays_itself() {
        let (dir, music, library) = two_songs();
        let (keep, song) = (id_of(&library, "keep.wav"), id_of(&library, "copy.wav"));
        library.set_favorite(&[song], true).unwrap();
        let away = dir.path().join("away.wav");
        fs::rename(music.join("copy.wav"), &away).unwrap();
        library.rescan();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        assert_eq!(library.missing_tracks().len(), 1);
        lock(&library.inner.steps_in).insert("a song to be linked", {
            let library = Arc::downgrade(&library);
            let music = music.clone();
            Box::new(move || {
                let library = library.upgrade().unwrap();
                fs::rename(&away, music.join("copy.wav")).unwrap();
                library.rescan();
                assert!(library.wait_for_scan(Duration::from_secs(30)));
            })
        });
        assert!(library.link_missing(song, keep).is_err());
        let song = library.track(song).expect("the song is there");
        assert!(song.available && song.favorite);
        assert!(!library.track(keep).unwrap().favorite);
    }

    /// A library of a music folder with two songs, `keep.wav` and `copy.wav`.
    fn two_songs() -> (tempfile::TempDir, PathBuf, Arc<Library>) {
        let dir = tempfile::tempdir().unwrap();
        let music = resolve_dir(dir.path()).join("music");
        fs::create_dir_all(&music).unwrap();
        write_wav(&music.join("keep.wav"));
        write_wav(&music.join("copy.wav"));
        let mut bytes = fs::read(music.join("copy.wav")).unwrap();
        bytes.extend_from_slice(&[0u8; 2]);
        fs::write(music.join("copy.wav"), bytes).unwrap();
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        assert_eq!(library.snapshot().len(), 2);
        (dir, music, library)
    }

    fn id_of(library: &Library, name: &str) -> TrackId {
        let snapshot = library.snapshot();
        let named = |t: &&Arc<Track>| t.path.file_name().is_some_and(|n| n == name);
        snapshot.tracks.iter().find(named).expect(name).id
    }

    /// A song whose album the listener corrected, and whose file is marked as one of a
    /// compilation (or no longer) since: the album it is on is the same right after
    /// the scan as after a restart. (The scan went by the mark the file had before.)
    #[test]
    fn a_corrected_song_follows_the_compilation_mark_of_its_file() {
        let (dir, library, id) = library_with_one_track();
        let change = correct::Change {
            album: correct::FieldChange::Set("Best Of".into()),
            ..correct::Change::default()
        };
        library.correct(&[id], &change).unwrap();
        let song = library.track(id).unwrap();
        assert_eq!(song.album, "Best Of");
        let root = song.root_id;

        // (As a scan gives it: the file with other tags, the same path.)
        for marked in [true, false] {
            let meta = fs::metadata(&song.path).unwrap();
            let art = Mutex::new(HashMap::new());
            let mut file = scan::read_file(
                &library.inner,
                &song.path,
                meta.len(),
                scan::mtime_ns(&meta),
                &art,
            )
            .unwrap();
            file.root_id = root;
            file.tags.compilation = marked;
            let stored = library
                .inner
                .try_commit_scanned(vec![file], &[], root, None);
            assert_eq!(stored.unwrap(), [(id, false)]);
            let shown = library.track(id).unwrap();
            assert_eq!(shown.album, "Best Of");
            assert_eq!(
                shown.album_key,
                album_key("Best Of", "", marked, &song.path),
                "marked: {marked}"
            );
        }
        drop(dir);
    }

    #[test]
    fn a_panicking_scan_does_not_leave_the_scanner_running() {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        write_wav(&music.join("a.wav"));
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        library
            .inner
            .panic_in_next_scan
            .store(true, Ordering::Relaxed);
        library.add_folder(&music).unwrap();
        assert!(
            library.wait_for_scan(Duration::from_secs(30)),
            "the scanner must come to rest after a failed scan"
        );
        let status = library.scan_status();
        assert!(!status.running);
        assert_eq!(status.errors, 1);
        assert_eq!(status.current_root, None);
        assert!(library.snapshot().is_empty());

        // The scan thread survived and the next scan works.
        library.rescan();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        assert_eq!(library.snapshot().len(), 1);
        assert_eq!(library.scan_status().errors, 0);
    }

    /// A scan that fails while it writes what was read (here: the app's own notifier
    /// panics when the first songs are shown), with far more files still to come than
    /// the scan keeps waiting to be written: the threads that walk the folder and
    /// read the files do not wait for ever for a writer that is gone. The scan is
    /// abandoned like any that fails, and the next one works.
    #[test]
    fn a_scan_that_fails_while_writing_does_not_hang_its_readers() {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        const FILES: usize = 900;
        for n in 0..FILES {
            write_wav(&music.join(format!("{n:04}.wav")));
        }
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        let armed = Arc::new(AtomicBool::new(true));
        library.set_notifier(Box::new({
            let armed = Arc::clone(&armed);
            let library = Arc::downgrade(&library);
            move || {
                // On the scan thread (the one that writes), once it has written a batch.
                let writing = std::thread::current().name() == Some("oneum-scan")
                    && library
                        .upgrade()
                        .is_some_and(|library| library.scan_status().tracks_added > 0);
                if writing && armed.swap(false, Ordering::Relaxed) {
                    panic!("simulated failure while a scan writes");
                }
            }
        }));
        library.add_folder(&music).unwrap();
        assert!(
            library.wait_for_scan(Duration::from_secs(30)),
            "the scan must end after its writer failed"
        );
        assert!(!armed.load(Ordering::Relaxed), "the failure happened");
        let status = library.scan_status();
        assert!(!status.running);
        assert_eq!(status.errors, 1);
        assert!(library.snapshot().len() < FILES, "the scan was abandoned");

        // The scan thread survived and the next scan takes in the rest.
        library.rescan();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        assert_eq!(library.snapshot().len(), FILES);
        assert_eq!(library.scan_status().errors, 0);
    }

    /// The order by track number goes by the disc first: by the tag, or by the folder
    /// of a disc the file lies in. The disc is worked out when a track comes into the
    /// library, and again when its tag or its place changes (what was worked out for
    /// the file where it lay before is not what it is now).
    #[test]
    fn the_disc_of_a_track_follows_its_tag_and_its_folder() {
        let order = |state: &State| -> Vec<TrackId> {
            let snapshot = LibrarySnapshot::build(
                state
                    .tracks
                    .values()
                    .map(|entry| (Arc::clone(&entry.track), Arc::clone(&entry.index)))
                    .collect(),
            );
            let mut indices: Vec<u32> = (0..snapshot.len() as u32).collect();
            snapshot.sort(&mut indices, SortKey::TrackNo, true);
            indices
                .iter()
                .map(|&i| snapshot.tracks[i as usize].id)
                .collect()
        };
        let at = |id: TrackId, path: &str, number: u32| {
            let mut track = crate::model::test_track(id);
            track.path = PathBuf::from(path);
            track.track_no = Some(number);
            track.disc_no = None;
            track
        };
        let mut state = State::default();
        state.insert(at(1, "/m/Album/CD1/02.flac", 2), false);
        state.insert(at(2, "/m/Album/CD2/01.flac", 1), false);
        state.insert(at(3, "/m/Album/CD1/01.flac", 1), false);
        assert_eq!(order(&state), [3, 1, 2], "the first disc's songs first");

        // The same song, moved into the second disc's folder: nothing of its text
        // changed, and it is of the second disc now.
        state.insert(at(1, "/m/Album/CD2/02.flac", 2), false);
        assert_eq!(order(&state), [3, 2, 1]);
        // A tag says more than a folder.
        let mut tagged = at(2, "/m/Album/CD2/01.flac", 1);
        tagged.disc_no = Some(3);
        state.insert(tagged, false);
        assert_eq!(order(&state), [3, 1, 2]);
    }

    #[test]
    fn resolved_paths_map_back_to_the_library_spelling() {
        let mut state = State::default();
        state.roots.push(RootState {
            id: 3,
            path: PathBuf::from("/Volumes/Link/Music"),
            canonical: PathBuf::from("/Volumes/Disk/Real Music"),
            online: true,
            last_scan_at: None,
            unconfirmed_after: None,
        });
        state.links.push(FollowedLink {
            root_id: 3,
            link: PathBuf::from("/Volumes/Link/Music/more"),
            target: PathBuf::from("/Volumes/Other"),
            text: PathBuf::from("/Volumes/Other"),
        });
        state.links.push(FollowedLink {
            root_id: 3,
            link: PathBuf::from("/Volumes/Link/Music/more/deep"),
            target: PathBuf::from("/Volumes/Other/Deep"),
            text: PathBuf::from("/Volumes/Other/Deep"),
        });
        let map = |path: &str| state.library_path(Path::new(path));
        assert_eq!(
            map("/Volumes/Disk/Real Music/a/b.flac"),
            (PathBuf::from("/Volumes/Link/Music/a/b.flac"), Some(3))
        );
        assert_eq!(
            map("/Volumes/Link/Music/a/b.flac"),
            (PathBuf::from("/Volumes/Link/Music/a/b.flac"), Some(3))
        );
        assert_eq!(
            map("/Volumes/Other/x.flac"),
            (PathBuf::from("/Volumes/Link/Music/more/x.flac"), Some(3))
        );
        assert_eq!(
            map("/Volumes/Other/Deep/y.flac"),
            (
                PathBuf::from("/Volumes/Link/Music/more/deep/y.flac"),
                Some(3)
            )
        );
        assert_eq!(
            map("/Users/me/Downloads/z.flac"),
            (PathBuf::from("/Users/me/Downloads/z.flac"), None)
        );
        // A sibling whose name merely starts the same is not inside the folder.
        assert_eq!(
            map("/Volumes/Disk/Real Music 2/z.flac"),
            (PathBuf::from("/Volumes/Disk/Real Music 2/z.flac"), None)
        );
    }

    /// What Windows answers when it resolves a path is the verbatim form of it; the
    /// library keeps and compares the plain one, where the two name the same file.
    #[test]
    fn a_verbatim_windows_path_is_given_in_its_plain_form() {
        let plain = |text: &str| plain_text(text);
        let same = |text: &str| Some(text.to_string());
        // A drive, a share.
        assert_eq!(
            plain(r"\\?\C:\Users\me\Music\a.flac"),
            same(r"C:\Users\me\Music\a.flac")
        );
        assert_eq!(plain(r"\\?\d:\음악\노래.flac"), same(r"d:\음악\노래.flac"));
        assert_eq!(plain(r"\\?\C:\"), same(r"C:\"));
        assert_eq!(plain(r"\\?\C:\Music\"), same(r"C:\Music\"));
        assert_eq!(
            plain(r"\\?\UNC\nas\music\Album\a.flac"),
            same(r"\\nas\music\Album\a.flac")
        );
        assert_eq!(plain(r"\\?\UNC\nas\music"), same(r"\\nas\music"));
        // Names with dots and spaces inside, and ones that only begin like a device.
        assert_eq!(
            plain(r"\\?\C:\Music\A.B. C\01. Intro .. live.flac"),
            same(r"C:\Music\A.B. C\01. Intro .. live.flac")
        );
        assert_eq!(
            plain(r"\\?\C:\Music\Concert\console.flac"),
            same(r"C:\Music\Concert\console.flac")
        );
        // However long: the plain path of a file deep down is still its path.
        let deep = format!(r"C:\Music\{}\a.flac", ["folder"; 60].join(r"\"));
        assert_eq!(plain(&format!(r"\\?\{deep}")), Some(deep));

        // Not in the verbatim form: nothing to do (so on every other system).
        for path in [
            r"C:\Music\a.flac",
            r"\\nas\music\a.flac",
            "/Users/me/Music/a.flac",
            "/storage/emulated/0/Music/a.flac",
            r"\\.\C:\Music\a.flac",
            "",
        ] {
            assert_eq!(plain(path), None, "{path}");
        }
        // Verbatim paths that have no plain form: a volume by its id, a drive without
        // a root, a share without a name.
        for path in [
            r"\\?\Volume{b75e2c83-0000-0000-0000-602f00000000}\Music\a.flac",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\a.flac",
            r"\\?\C:",
            r"\\?\C:Music\a.flac",
            r"\\?\UNC\",
            r"\\?\",
        ] {
            assert_eq!(plain(path), None, "{path}");
        }
        // Names that mean something else in a plain path: they end with a dot or a
        // space, are a step up or nowhere, hold a slash, are empty, or are a device's.
        for path in [
            r"\\?\C:\Music\Album.\a.flac",
            r"\\?\C:\Music\Album \a.flac",
            r"\\?\C:\Music\a.flac.",
            r"\\?\C:\Music\..\a.flac",
            r"\\?\C:\Music\.\a.flac",
            r"\\?\C:\Music\AC/DC\a.flac",
            r"\\?\C:\Music\\a.flac",
            r"\\?\C:\Music\NUL",
            r"\\?\C:\Music\nul.flac",
            r"\\?\C:\Music\Aux\a.flac",
            r"\\?\C:\Music\COM1 .txt",
            r"\\?\C:\Music\lpt9.tar.gz",
            r"\\?\UNC\nas\music\con\a.flac",
        ] {
            assert_eq!(plain(path), None, "{path}");
        }
        // As a path: only a verbatim one changes.
        assert_eq!(
            plain_path(Path::new(r"\\?\C:\Music\a.flac")),
            Some(PathBuf::from(r"C:\Music\a.flac"))
        );
        assert_eq!(plain_path(Path::new("/Users/me/Music/a.flac")), None);
    }

    /// A file opened by itself on Windows was kept, up to 0.3.1, under the verbatim
    /// form of its path. Now that every path is plain, such a row would be a second
    /// path for its file: opened again, or met by the scan of a folder added since,
    /// the file would be a new song beside the old one. It is given the plain path
    /// when the library is opened, with all that was done with the song; a path
    /// that has no plain form is left as it is.
    #[test]
    fn a_track_kept_under_a_verbatim_path_gets_the_plain_one_when_the_library_opens() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("song.wav");
        write_wav(&file);
        let paths = || LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        let (library, _) = Library::open(paths()).unwrap();
        // The rows as that version wrote them (the paths are text here: only the
        // library's own handling of them is in question).
        let keep = |path: &str| -> TrackId {
            let meta = fs::metadata(&file).unwrap();
            let folder_art: FolderArt = Mutex::new(HashMap::new());
            let mut read = scan::read_file(
                &library.inner,
                &file,
                meta.len(),
                scan::mtime_ns(&meta),
                &folder_art,
            )
            .unwrap();
            read.path = PathBuf::from(path);
            library.inner.commit_scanned(vec![read], &[], None, None)[0].0
        };
        let song = keep(r"\\?\C:\Users\me\Downloads\song.wav");
        let shared = keep(r"\\?\UNC\nas\music\song.wav");
        let odd = keep(r"\\?\C:\Users\me\Downloads\nul.wav");
        library.set_favorite(&[song], true).unwrap();
        library.record_play(song);
        library.shutdown();
        drop(library);

        for _ in 0..2 {
            let (library, _) = Library::open(paths()).unwrap();
            let track = library.track(song).expect("the row is the one it was");
            assert_eq!(track.path, Path::new(r"C:\Users\me\Downloads\song.wav"));
            assert!(track.favorite);
            assert_eq!(track.play_count, 1);
            assert_eq!(
                track.album_key,
                album_key(&track.album, &track.album_artist, false, &track.path),
                "the album is the one of the path it has now"
            );
            assert_eq!(
                library.track(shared).unwrap().path,
                Path::new(r"\\nas\music\song.wav")
            );
            assert_eq!(
                library.track(odd).unwrap().path,
                Path::new(r"\\?\C:\Users\me\Downloads\nul.wav")
            );
            assert_eq!(library.snapshot().len(), 3);
            // (Opened once more: the paths were written, not only shown.)
            library.shutdown();
        }
    }

    /// The songs of a music folder that is kept in the verbatim form stay in it, too:
    /// the scan names its files by the folder's path, and would take every song that
    /// was given the plain one alone for gone, and its file for a new song.
    #[test]
    fn the_songs_of_a_folder_kept_under_a_verbatim_path_stay_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("song.wav");
        write_wav(&file);
        let paths = || LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        let (library, _) = Library::open(paths()).unwrap();
        let folder = lock(&library.inner.db)
            .insert_root(Path::new(r"\\?\C:\Music"))
            .unwrap();
        library.shutdown();
        drop(library);
        let (library, _) = Library::open(paths()).unwrap();
        let meta = fs::metadata(&file).unwrap();
        let folder_art: FolderArt = Mutex::new(HashMap::new());
        let mut read = scan::read_file(
            &library.inner,
            &file,
            meta.len(),
            scan::mtime_ns(&meta),
            &folder_art,
        )
        .unwrap();
        read.path = PathBuf::from(r"\\?\C:\Music\song.wav");
        read.root_id = Some(folder);
        let song = library.inner.commit_scanned(vec![read], &[], None, None)[0].0;
        library.shutdown();
        drop(library);

        let (library, report) = Library::open(paths()).unwrap();
        assert_eq!(library.roots()[0].path, Path::new(r"\\?\C:\Music"));
        assert_eq!(library.track(song).unwrap().root_id, Some(folder));
        assert_eq!(
            library.track(song).unwrap().path,
            Path::new(r"\\?\C:\Music\song.wav")
        );
        assert_eq!(report.album_keys_changed, []);
        library.shutdown();
    }

    /// A music folder that is handed over in the verbatim form, as Windows resolves a
    /// path, is kept in the plain one; and its songs are the ones they were when the
    /// library is opened again.
    #[cfg(windows)]
    #[test]
    fn a_folder_added_by_its_verbatim_path_is_kept_under_the_plain_one() {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        write_wav(&music.join("song.wav"));
        let verbatim = fs::canonicalize(&music).unwrap();
        assert!(verbatim.to_str().unwrap().starts_with(r"\\?\"));
        let plain = resolved(&music).unwrap();
        let paths = || LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        let mut songs = Vec::new();
        for _ in 0..2 {
            let (library, report) = Library::open(paths()).unwrap();
            assert_eq!(report.album_keys_changed, []);
            match library.add_folder(&verbatim) {
                Ok(_) => assert!(songs.is_empty()),
                Err(error) => assert!(matches!(error, LibraryError::AlreadyAdded)),
            }
            library.rescan();
            assert!(library.wait_for_scan(Duration::from_secs(30)));
            assert_eq!(library.roots()[0].path, plain);
            let snapshot = library.snapshot();
            let now: Vec<_> = (snapshot.tracks.iter())
                .map(|track| (track.id, track.path.clone(), track.available))
                .collect();
            assert_eq!(now.len(), 1);
            assert_eq!(now[0].1, plain.join("song.wav"));
            assert!(now[0].2);
            if !songs.is_empty() {
                assert_eq!(now, songs);
            }
            songs = now;
            library.shutdown();
        }
    }

    #[test]
    fn shared_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Library>();
        assert_send_sync::<LibrarySnapshot>();
        assert_send_sync::<PreparedQuery>();
        assert_send_sync::<ScanStatus>();
        assert_send_sync::<LibraryError>();
    }

    /// A thread that does not come back (reading from a network volume that went away)
    /// does not keep the app from quitting.
    #[test]
    fn quitting_does_not_wait_for_ever_for_a_thread_that_is_stuck() {
        let (_dir, library, _) = library_with_one_track();
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        library.inner.spawn("stuck", move |_| {
            let _ = stuck.recv();
        });
        let started = std::time::Instant::now();
        library.shutdown();
        let waited = started.elapsed();
        assert!(waited >= SHUTDOWN_PATIENCE, "it was waited for: {waited:?}");
        assert!(
            waited < SHUTDOWN_PATIENCE + Duration::from_secs(2),
            "{waited:?}"
        );
        drop(release);
    }
    /// The music folders are asked at the same time, and one that does not answer is
    /// not waited for beyond the time they have together.
    #[test]
    fn a_folder_that_does_not_answer_does_not_hold_up_the_others() {
        let paths: Vec<PathBuf> = ["a", "slow", "b"].iter().map(PathBuf::from).collect();
        let started = std::time::Instant::now();
        let answers = asked_together(&paths, Duration::from_millis(300), |path| {
            if path == Path::new("slow") {
                std::thread::sleep(Duration::from_secs(5));
            }
            path.to_string_lossy().to_uppercase()
        });
        assert_eq!(
            answers,
            [Some("A".to_string()), None, Some("B".to_string())]
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        // All of them answer: nothing is waited for.
        let started = std::time::Instant::now();
        let answers = asked_together(&paths, Duration::from_secs(30), Path::to_path_buf);
        assert_eq!(answers.len(), 3);
        assert!(answers.iter().all(Option::is_some));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(asked_together(&[], Duration::from_secs(30), |_| ()).is_empty());
    }
}
