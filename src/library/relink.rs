//! A song whose file is gone, the files in the library it may have gone to, and the
//! listener's choice of one of them: the file that is chosen takes over what was done
//! with the song (stars, a heart, plays, places in playlists), and the choice can be
//! taken back.
//!
//! A scan links a moved file by itself only where nothing can be mistaken (the same
//! size, length and tags, and no print that says the sound is other: see
//! `scan::relink_moved`). What it leaves is here: a file given new tags as it was
//! moved (the same sound at the start is not enough to be sure), one that was encoded
//! anew, a song bought again in another format. Nothing is linked without the
//! listener.
use super::duplicates::folded;
use super::{Library, LibraryError, lock, loudness, note_merged, scan};
use crate::model::{Track, TrackId};
use crate::storage::db::AbsorbUndo;
use std::collections::HashSet;
use std::sync::Arc;

/// The most candidates that are offered for one song.
pub const MAX_CANDIDATES: usize = 12;

/// Why a file may be the one a missing song's file went to, the surest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Likeness {
    /// The same sound at the start: the print that was made of the missing file while
    /// it was there is this file's (`audio::decoder::sound_print`), and the two are of
    /// one length. Most likely the same recording under other tags or another name,
    /// but a print is of the start of the audio only: the listener hears it first.
    SameSound,
    /// The same size, length and codec, where the sound of the missing file is not
    /// known (no print of it was made): most likely a copy.
    SameFile,
    /// The same length, codec, rate, channels and bits, where the sound of the
    /// missing file is not known.
    SameShape,
    /// The same title by the same artist: another edition, another format.
    SameTitle,
}

/// A file a missing song may have gone to.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub track: Arc<Track>,
    pub likeness: Likeness,
}

/// A link the listener made ([`Library::link_missing`]), with what it takes to take
/// it back ([`Library::unlink`]) while the app runs.
#[derive(Debug, Clone)]
pub struct Relinked {
    /// The song that was missing (it is gone from the library now).
    pub gone: TrackId,
    /// The file that took over what was done with it.
    pub kept: TrackId,
    /// The missing song's title, for what is said of the link.
    pub title: String,
    undo: AbsorbUndo,
    /// The file of the song that went, where it is still there and is passed by
    /// from now on (a copy taken out of the library: see `Library::fold_copy`).
    removed: Option<std::path::PathBuf>,
}

impl Relinked {
    /// A copy that was taken out of the library (see `Library::fold_copy`).
    pub(super) fn of_copy(
        gone: TrackId,
        kept: TrackId,
        title: String,
        file: std::path::PathBuf,
        undo: AbsorbUndo,
    ) -> Self {
        Self {
            gone,
            kept,
            title,
            undo,
            removed: Some(file),
        }
    }

    /// Whether it was a copy taken out of the library rather than a missing song
    /// linked to a file.
    pub fn is_copy(&self) -> bool {
        self.removed.is_some()
    }
}

/// The music folders that are away (a drive that is unplugged).
fn folders_away(state: &super::State) -> HashSet<i64> {
    state
        .roots
        .iter()
        .filter(|root| !root.online)
        .map(|root| root.id)
        .collect()
}

/// Whether a track is a missing song: its file is gone, and not with a folder that
/// is away (such a song comes back with its folder, and is nobody's to link).
fn is_missing(track: &Track, away: &HashSet<i64>) -> bool {
    !track.available
        && !Library::is_remote(track.id)
        && track.root_id.is_none_or(|root| !away.contains(&root))
}

impl Library {
    /// The songs whose file is gone: kept because the listener did something with
    /// them (stars, a heart, a playlist), and not there to be played. Not the songs
    /// of a folder that is away (a drive that is unplugged): those come back with
    /// it. In the order of their artists, albums and titles.
    pub fn missing_tracks(&self) -> Vec<Arc<Track>> {
        let state = lock(&self.inner.state);
        let away = folders_away(&state);
        let mut missing: Vec<Arc<Track>> = state
            .tracks
            .values()
            .map(|entry| &entry.track)
            .filter(|track| is_missing(track, &away))
            .cloned()
            .collect();
        drop(state);
        // (The words of each song folded once, not at every comparison.)
        missing.sort_by_cached_key(|t| {
            (
                folded(&t.artist),
                folded(&t.album),
                t.track_no,
                folded(&t.title),
                t.id,
            )
        });
        missing
    }

    /// How many missing songs there are (see [`Library::missing_tracks`]), without
    /// listing them: for what only says whether there are any, and how many.
    pub fn missing_count(&self) -> usize {
        let state = lock(&self.inner.state);
        let away = folders_away(&state);
        state
            .tracks
            .values()
            .filter(|entry| is_missing(&entry.track, &away))
            .count()
    }

    /// Whether the track `id` is a missing song (see [`Library::missing_tracks`]).
    pub fn is_missing_song(&self, id: TrackId) -> bool {
        self.missing_track(id).is_some()
    }

    /// The track `id`, if it is a missing song (see [`Library::missing_tracks`]).
    fn missing_track(&self, id: TrackId) -> Option<Arc<Track>> {
        let state = lock(&self.inner.state);
        let track = &state.tracks.get(&id)?.track;
        is_missing(track, &folders_away(&state)).then(|| Arc::clone(track))
    }

    /// The files in the library that the missing song `gone` may have gone to, the
    /// likeliest first (see [`Likeness`]), at most [`MAX_CANDIDATES`]. None for a
    /// song that is not missing. Reads the database and, for a few files, the
    /// start of their audio: not for the UI thread.
    pub fn relink_candidates(&self, gone: TrackId) -> Vec<Candidate> {
        let Some(missing) = self.missing_track(gone) else {
            return Vec::new();
        };
        let (print, same_sound): (Option<[u8; 16]>, HashSet<TrackId>) = {
            let db = lock(&self.inner.db);
            let print = db.print_of(gone).ok().flatten();
            let same = print
                .and_then(|print| db.tracks_with_print(&print).ok())
                .unwrap_or_default();
            (print, same.into_iter().collect())
        };
        let (title, artist) = (folded(&missing.title), folded(&missing.artist));
        let same_title = |track: &Track| {
            !title.is_empty()
                && !artist.is_empty()
                && folded(&track.title) == title
                && folded(&track.artist) == artist
        };
        let snapshot = self.snapshot();
        let mut found: Vec<Candidate> = Vec::new();
        for track in snapshot
            .tracks
            .iter()
            .filter(|t| t.available && t.id != gone)
        {
            let same_length = track.duration_ms == missing.duration_ms;
            let by_file =
                same_length && track.file_size == missing.file_size && track.codec == missing.codec;
            let mut likeness = if same_length && same_sound.contains(&track.id) {
                Likeness::SameSound
            } else if by_file {
                Likeness::SameFile
            } else if scan::same_shape(&missing, track) {
                Likeness::SameShape
            } else if same_title(track) {
                Likeness::SameTitle
            } else {
                continue;
            };
            // Where the sound of the missing file is known, a file that is alike in
            // size or shape only is asked for its own: the same makes it the same
            // recording, another makes it another song (which may still be the same
            // title in another edition).
            if let (Some(print), Likeness::SameFile | Likeness::SameShape) = (print, likeness) {
                let kept = lock(&self.inner.db).print_of(track.id).ok().flatten();
                let its = kept.or_else(|| crate::audio::decoder::sound_print(&track.path));
                likeness = match its {
                    Some(its) if its == print => Likeness::SameSound,
                    Some(_) if same_title(track) => Likeness::SameTitle,
                    Some(_) => continue,
                    None => likeness,
                };
            }
            found.push(Candidate {
                track: Arc::clone(track),
                likeness,
            });
        }
        found.sort_by(|a, b| {
            let key = |c: &Candidate| {
                (
                    c.likeness,
                    c.track.duration_ms.abs_diff(missing.duration_ms),
                    std::cmp::Reverse(c.track.is_lossless()),
                    std::cmp::Reverse(c.track.sample_rate),
                    c.track.path.clone(),
                )
            };
            key(a).cmp(&key(b))
        });
        found.truncate(MAX_CANDIDATES);
        found
    }

    /// Links the missing song `gone` to the file `to`: `to` takes over what the
    /// listener did with the song (its heart, its stars where it has none of its
    /// own, its plays, the earlier of the two dates added, its places in playlists
    /// and in the history), and the missing song leaves the library. `to` stays the
    /// track it is. Asked for by the listener, who chose the file; what is returned
    /// takes it back ([`Library::unlink`]). Blocking.
    pub fn link_missing(&self, gone: TrackId, to: TrackId) -> Result<Relinked, LibraryError> {
        if gone == to || Library::is_remote(to) {
            return Err(LibraryError::NotFound);
        }
        let (Some(missing), Some(target)) = (self.missing_track(gone), self.track(to)) else {
            return Err(LibraryError::NotFound);
        };
        if !target.available {
            return Err(LibraryError::NotFound);
        }
        // What the library says of a file is as of its last scan: a file that is
        // back where it was is no missing song (the scan that is asked for here
        // finds it), and is not handed over to another; and a file that went since
        // the window listed it is none to hand the song over to (the scan finds it
        // gone). Each only where it is plainly so: a sheet's track is not back while
        // its sheet is there without its audio file or without that track, and a file
        // that cannot be looked at (a folder that cannot be opened) is not back.
        if scan::file_is_there(&missing.path) || !scan::file_is_there(&target.path) {
            self.rescan();
            return Err(LibraryError::NotFound);
        }
        self.inner.step_in("a song to be linked");
        let undo = {
            let mut db = lock(&self.inner.db);
            // (Asked again now that no scan can write: one may just have found it.)
            if self.missing_track(gone).is_none() {
                return Err(LibraryError::NotFound);
            }
            let Some((row, undo)) = db.absorb_track_undoable(to, gone)? else {
                return Err(LibraryError::NotFound);
            };
            note_merged(&self.inner, gone, to);
            let mut state = lock(&self.inner.state);
            let left = state.remove(gone);
            let mut albums = HashSet::new();
            let now = loudness::insert_merged(&mut state, row, &mut albums);
            if let Some(left) = left {
                // (Its album may be gone with it: a pin on it goes along.)
                state.album_moved(left.album_key, now);
            }
            drop(state);
            loudness::forget_albums(&mut db, &self.inner.state, &albums);
            undo
        };
        self.inner.reload_playlists();
        self.inner.publish();
        tracing::info!("a missing song was linked to a file by hand");
        Ok(Relinked {
            gone,
            kept: to,
            title: missing.title.clone(),
            undo,
            removed: None,
        })
    }

    /// Takes a link back: the song is missing again, with what was done with it, and
    /// the file it was linked to is as it was (what was done with that file since
    /// stays). Where the song's own file has come back since and is in the library as
    /// a song of its own, that song gets what was done with it. `NotFound` when there
    /// is nothing to take back or it cannot be: it was taken back already, the file
    /// left the library, the file it was linked to is where the song's file was, the
    /// song's music folder left the library, the app was started anew since, or the
    /// database turned it down in a way that would come again. Another error (the
    /// database was busy, say) leaves the link as it was, to be taken back again.
    pub fn unlink(&self, relinked: &Relinked) -> Result<(), LibraryError> {
        {
            let mut db = lock(&self.inner.db);
            let undone = match db.undo_absorb(&relinked.undo) {
                Ok(undone) => undone,
                Err(err) if crate::storage::db::is_transient(&err) => return Err(err.into()),
                Err(err) => {
                    tracing::warn!(%err, "a link could not be taken back");
                    return Err(LibraryError::NotFound);
                }
            };
            let Some((back, kept)) = undone else {
                return Err(LibraryError::NotFound);
            };
            if back.track.id == relinked.gone {
                lock(&self.inner.merged).remove(&relinked.gone);
            } else {
                // (What still names the song, a queue say, finds it in its file.)
                note_merged(&self.inner, relinked.gone, back.track.id);
            }
            let mut state = lock(&self.inner.state);
            let mut albums = HashSet::new();
            loudness::insert_merged(&mut state, back, &mut albums);
            loudness::insert_merged(&mut state, kept, &mut albums);
            drop(state);
            loudness::forget_albums(&mut db, &self.inner.state, &albums);
            // (The song's plays are its own again.)
            self.inner.reload_recent_plays(&db);
        }
        // (A copy that was taken out of the library: its file is not passed by any more.
        // Only now that it is back: where it cannot be, it stays out, and the next scan
        // does not bring it back as a new song.)
        if let Some(file) = &relinked.removed {
            self.inner.forget_removed(|path| path == file);
        }
        self.inner.reload_playlists();
        self.inner.publish();
        tracing::info!("a link made by hand was taken back");
        Ok(())
    }
}
