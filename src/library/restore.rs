//! The app's own copies of its database (see `storage::backups`): made about once a
//! day while the app runs, and taken in again when the listener asks for what one of
//! them knew.
//!
//! Taking one in merges, as library data from a file is merged (see `backup`): it
//! brings back stars, plays, corrections, playlists and saved searches that are gone
//! since, and takes nothing away of what is there now. (The whole of a copy takes the
//! database's place only when the database is damaged: see `Db::open`.)
use super::backup::{DataImport, Known, Search, data_of, named};
use super::{Library, LibraryError, lock};
use crate::model::{Track, TrackId};
use crate::storage::backups::{self, Backup};
use crate::storage::db::{DB_FILE_NAME, Db, DbError};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Where a copy keeps the saved searches of its day (as `backup::Search`), which the
/// settings hold.
const SEARCHES_KEY: &str = "saved_searches";
/// The folder a copy is opened in, below that of the copies.
const OPENED_DIR: &str = "opened";

/// One at a time: they share the folder a copy is opened in.
static OPENING: Mutex<()> = Mutex::new(());

impl Library {
    /// The copies there are, the newest first. Reads their folder.
    pub fn backups(&self) -> Vec<Backup> {
        backups::list(&self.inner.db_path)
    }

    /// Makes a copy if it is time for one at `now` (Unix seconds), with the saved
    /// searches as they are then. Not of a library that holds nothing, and not while a
    /// folder is scanned (a copy of half a library would stand for a day). Blocking;
    /// the library goes on working meanwhile.
    pub fn back_up_if_due(
        &self,
        now: i64,
        searches: impl FnOnce() -> Vec<Search>,
    ) -> Result<Option<Backup>, LibraryError> {
        let empty = self.snapshot().is_empty() && lock(&self.inner.playlists).is_empty();
        if empty || self.scan_status().running || !backups::is_due(&self.backups(), now) {
            return Ok(None);
        }
        self.back_up(now, &searches()).map(Some)
    }

    /// Makes a copy, whether it is time for one or not. Blocking.
    pub fn back_up(&self, now: i64, searches: &[Search]) -> Result<Backup, LibraryError> {
        let searches = serde_json::to_string(searches)
            .map_err(|error| LibraryError::Io(std::io::Error::other(error)))?;
        let backup = backups::make(&self.inner.db_path, now, &[(SEARCHES_KEY, &searches)])?;
        tracing::info!(bytes = backup.bytes, "the library database was copied");
        Ok(backup)
    }

    /// Brings back what `backup` knew of the songs that are in the library, merged into
    /// what is known of them now. The copy itself is only read. Blocking.
    pub fn bring_back(&self, backup: &Backup) -> Result<DataImport, LibraryError> {
        let _one = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        // (Opened as any database is, which may write to it: one of an earlier version
        // of the app is upgraded first. So it is a copy of the copy that is opened.)
        let dir = backups::folder_of(&self.inner.db_path).join(OPENED_DIR);
        let clear = || match std::fs::remove_dir_all(&dir) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
        clear()?;
        std::fs::create_dir_all(&dir)?;
        let taken = self.bring_back_from(&backup.path, &dir.join(DB_FILE_NAME));
        if let Err(error) = clear() {
            tracing::warn!(%error, "a copy that was opened could not be removed");
        }
        taken
    }

    fn bring_back_from(&self, backup: &Path, opened: &Path) -> Result<DataImport, LibraryError> {
        std::fs::copy(backup, opened)?;
        let copy = Db::open(opened)?;
        if copy.recovered_corrupt_db.is_some() {
            return Err(LibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the copy of the library database is damaged",
            )));
        }
        let (tracks, known, searches) = knowledge_of(&copy.db)?;
        let roots = copy.db.roots()?;
        drop(copy);
        let folders: HashMap<i64, &Path> = roots
            .iter()
            .map(|root| (root.id, root.path.as_path()))
            .collect();
        let songs = named(&folders, tracks.iter());
        // The songs of this library that they are: those at the same place, and those
        // of the same row, of the same size and length, where a file was moved since.
        // (The names, by which songs of another device are found, are asked for the
        // rest: a row may be another song's after the library was begun anew.)
        let same: HashMap<u32, TrackId> = {
            let state = lock(&self.inner.state);
            let mut taken: std::collections::HashSet<TrackId> = std::collections::HashSet::new();
            let mut same = HashMap::new();
            for (at, song) in songs.iter().enumerate() {
                if let Some(id) = state.by_path.get(&song.track.path)
                    && taken.insert(*id)
                {
                    same.insert(at as u32, *id);
                }
            }
            for (at, song) in songs.iter().enumerate() {
                let alike = |track: &Track| {
                    track.file_size == song.track.file_size
                        && track.duration_ms == song.track.duration_ms
                };
                if !same.contains_key(&(at as u32))
                    && (state.tracks.get(&song.id)).is_some_and(|here| alike(&here.track))
                    && taken.insert(song.id)
                {
                    same.insert(at as u32, song.id);
                }
            }
            same
        };
        self.take_in(data_of(&songs, known, &searches), same)
    }
}

/// The songs a copy knows, what it knows of them, and its saved searches.
type Copied = (Vec<Arc<Track>>, Known, Vec<Search>);

/// What a copy of the database holds of its songs: the songs as their files have them,
/// what is known of them, and the saved searches of its day.
fn knowledge_of(db: &Db) -> Result<Copied, DbError> {
    let mut corrections = HashMap::new();
    let tracks: Vec<Arc<Track>> = db
        .load_tracks()?
        .into_iter()
        .map(|stored| {
            if let Some(correction) = stored.correction.filter(|c| !c.is_empty()) {
                corrections.insert(stored.track.id, correction);
            }
            Arc::new(stored.track)
        })
        .collect();
    let mut playlists: Vec<(i64, String, Vec<TrackId>)> = (db.playlists()?.into_iter())
        .map(|(id, name)| (id, name, Vec::new()))
        .collect();
    let place: HashMap<i64, usize> = (playlists.iter().enumerate())
        .map(|(at, (id, _, _))| (*id, at))
        .collect();
    for (playlist, _, track) in db.all_playlist_items()? {
        if let Some(&at) = place.get(&playlist) {
            playlists[at].2.push(track);
        }
    }
    let searches = db
        .kv_get(SEARCHES_KEY)?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let known = Known {
        corrections,
        places: db.resume_points_dated()?.into_iter().collect(),
        plays: db.plays_since(i64::MIN)?,
        playlists: (playlists.into_iter())
            .map(|(_, name, tracks)| (name, tracks))
            .collect(),
    };
    Ok((tracks, known, searches))
}
