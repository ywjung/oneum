//! What the listener corrects of songs' details in the library: the title and track
//! number of a song, and the artist, album, album artist, genre, year and disc number
//! of one song or of many at once, with what each song had before kept to take it back.
//! The corrections are kept in the app's database and laid over what the files' tags
//! say (`model::Correction`): no music file is ever written to.
use super::{Library, LibraryError, State, lock, loudness};
use crate::model::{Correction, FileText, TrackId};
use crate::storage::db::Db;
use std::collections::HashSet;
use std::sync::Arc;

/// What becomes of one field of the songs that are corrected.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FieldChange<T> {
    /// Left as it is (corrected or not).
    #[default]
    Keep,
    /// Set to this, for every song (where a file says the same, nothing is kept).
    Set(T),
    /// Back to what each song's file says: its correction is let go.
    FromFile,
}

impl<T: Clone> FieldChange<T> {
    fn applied(&self, before: Option<T>) -> Option<T> {
        match self {
            FieldChange::Keep => before,
            FieldChange::Set(value) => Some(value.clone()),
            FieldChange::FromFile => None,
        }
    }
}

/// A correction of the details of songs, one or many at once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Change {
    pub title: FieldChange<String>,
    pub artist: FieldChange<String>,
    pub album: FieldChange<String>,
    pub album_artist: FieldChange<String>,
    pub genre: FieldChange<String>,
    /// `Set(None)`: no year (so the two numbers below).
    pub year: FieldChange<Option<i32>>,
    pub disc: FieldChange<Option<u32>>,
    pub track: FieldChange<Option<u32>>,
}

impl Change {
    /// Whether it changes anything.
    pub fn changes(&self) -> bool {
        *self != Change::default()
    }

    /// The correction a song has after it, from the one it had (`before`). What
    /// the file says is left to the caller to let go (`Correction::beyond`).
    pub fn applied(&self, before: &Correction) -> Correction {
        Correction {
            title: self.title.applied(before.title.clone()),
            artist: self.artist.applied(before.artist.clone()),
            album: self.album.applied(before.album.clone()),
            album_artist: self.album_artist.applied(before.album_artist.clone()),
            genre: self.genre.applied(before.genre.clone()),
            year: self.year.applied(before.year),
            disc: self.disc.applied(before.disc),
            track: self.track.applied(before.track),
        }
    }
}

/// Corrections that were made, with what it takes to take them back
/// ([`Library::restore_corrections`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Corrected {
    /// Each song that was changed, with the correction it had before.
    pub before: Vec<(TrackId, Correction)>,
    /// The album the first of the songs is on now (its album key), so that a page
    /// of the album they were on can follow them.
    pub album_key: Option<u64>,
    /// The albums that are gone by it, each with the one its songs are on now (their
    /// keys, old and new): what is kept elsewhere under an album's key (a pin) follows
    /// by this, as by `library::OpenReport::album_keys_changed`.
    pub album_keys_changed: Vec<(u64, u64)>,
}

/// Which albums are gone after songs went to others (`moved`: the album of each song
/// before and after), each with the one that most of its songs went to.
pub(super) fn albums_followed(state: &State, mut moved: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    if moved.is_empty() {
        return moved;
    }
    moved.sort_unstable();
    let mut followed: Vec<((u64, u64), usize)> = Vec::new();
    for songs in moved.chunk_by(|a, b| a == b) {
        let (went, count) = (songs[0], songs.len());
        match followed.last_mut() {
            Some((other, most)) if other.0 == went.0 => {
                if count > *most {
                    (*other, *most) = (went, count);
                }
            }
            _ => followed.push((went, count)),
        }
    }
    let there: HashSet<u64> = state.tracks.values().map(|e| e.track.album_key).collect();
    followed
        .into_iter()
        .map(|(went, _)| went)
        .filter(|(before, _)| !there.contains(before))
        .collect()
}

impl Library {
    /// The details of a song as its file has them, where the library holds others
    /// (see `model::Correction`); `None` where nothing is corrected.
    pub fn file_text(&self, id: TrackId) -> Option<Arc<FileText>> {
        lock(&self.inner.state).tracks.get(&id)?.file.clone()
    }

    /// What the listener corrected of a song, if anything.
    pub fn correction(&self, id: TrackId) -> Option<Correction> {
        lock(&self.inner.state).correction(id).cloned()
    }

    /// Corrects the details of songs in the library (`ids`; songs of media
    /// servers and songs that are not there are passed over) as `change` says.
    /// Nothing is written to their files. What is set to what a song's file says is
    /// no correction for that song. All of them or none: `Err` when the database
    /// would not take it. Blocking.
    pub fn correct(&self, ids: &[TrackId], change: &Change) -> Result<Corrected, LibraryError> {
        let wanted: Vec<(TrackId, Correction, Correction)> = {
            let state = lock(&self.inner.state);
            ids.iter()
                .filter(|id| !Library::is_remote(**id))
                .filter_map(|&id| {
                    let file = state.tracks.get(&id)?.as_file();
                    let before = state.correction(id).cloned().unwrap_or_default();
                    let after = change.applied(&before).beyond(&FileText::of(&file));
                    Some((id, before, after))
                })
                .filter(|(_, before, after)| before != after)
                .collect()
        };
        let album_key = |library: &Library| {
            ids.first().and_then(|id| {
                lock(&library.inner.state)
                    .tracks
                    .get(id)
                    .map(|e| e.track.album_key)
            })
        };
        if wanted.is_empty() {
            return Ok(Corrected {
                before: Vec::new(),
                album_key: album_key(self),
                album_keys_changed: Vec::new(),
            });
        }
        let rows: Vec<(TrackId, Correction)> = wanted
            .iter()
            .map(|(id, _, after)| (*id, after.clone()))
            .collect();
        let album_keys_changed = self.write_corrections(&rows)?;
        tracing::info!(songs = rows.len(), "details corrected in the library");
        Ok(Corrected {
            before: wanted
                .into_iter()
                .map(|(id, before, _)| (id, before))
                .collect(),
            album_key: album_key(self),
            album_keys_changed,
        })
    }

    /// Takes corrections back: each song has the correction it had before
    /// (`Corrected::before`). Tells which albums are gone by that, as
    /// `Corrected::album_keys_changed`. Blocking.
    pub fn restore_corrections(
        &self,
        corrected: &Corrected,
    ) -> Result<Vec<(u64, u64)>, LibraryError> {
        self.write_corrections(&corrected.before)
    }

    /// Writes corrections to the database, and lays them over the songs in memory. The
    /// albums that songs came to or left by it are to be measured again (see
    /// `loudness::forget_albums`). Tells which albums are gone.
    fn write_corrections(
        &self,
        rows: &[(TrackId, Correction)],
    ) -> Result<Vec<(u64, u64)>, LibraryError> {
        let changed = {
            let mut db = lock(&self.inner.db);
            let flags = db.set_corrections(rows)?;
            self.lay_corrections(&mut db, rows, &flags)
        };
        self.inner.publish();
        Ok(changed)
    }

    /// Lays corrections that `db`, which is held, has just taken over the songs in
    /// memory (`flags`: what it says of the songs, see `Db::set_corrections`). Tells
    /// which albums are gone, as [`Self::write_corrections`].
    pub(super) fn lay_corrections(
        &self,
        db: &mut Db,
        rows: &[(TrackId, Correction)],
        flags: &[Option<bool>],
    ) -> Vec<(u64, u64)> {
        let mut state = lock(&self.inner.state);
        let mut moved: Vec<(u64, u64)> = Vec::new();
        for ((id, correction), &flag) in rows.iter().zip(flags) {
            let before = state.tracks.get(id).map(|entry| entry.track.album_key);
            if flag.is_some()
                && let Some(before) = before
                && let Some(now) = state.set_correction(*id, Some(correction.clone()), flag)
                && before != now.album_key
            {
                moved.push((before, now.album_key));
            }
        }
        let albums: HashSet<u64> = moved.iter().flat_map(|(a, b)| [*a, *b]).collect();
        let changed = albums_followed(&state, moved);
        state.corrected_albums.extend(&changed);
        drop(state);
        loudness::forget_albums(db, &self.inner.state, &albums);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_laid_over_what_was_corrected_before() {
        let before = Correction {
            album: Some("Old".into()),
            album_artist: Some("Band".into()),
            year: Some(Some(1999)),
            ..Correction::default()
        };
        let change = Change {
            title: FieldChange::Set("Right".into()),
            album: FieldChange::Set("New".into()),
            album_artist: FieldChange::FromFile,
            disc: FieldChange::Set(Some(2)),
            ..Change::default()
        };
        assert_eq!(
            change.applied(&before),
            Correction {
                title: Some("Right".into()),
                album: Some("New".into()),
                year: Some(Some(1999)),
                disc: Some(Some(2)),
                ..Correction::default()
            }
        );
        assert_eq!(Change::default().applied(&before), before);
        assert!(!Change::default().changes() && change.changes());
        // What the file says already is no correction.
        let mut file = crate::model::test_track(1);
        file.album = "Same".into();
        file.album_artist = "Band".into();
        file.year = Some(2001);
        let set = Correction {
            album: Some("Same".into()),
            album_artist: Some("Other".into()),
            year: Some(None),
            disc: Some(None),
            track: Some(file.track_no),
            ..Correction::default()
        };
        assert_eq!(
            set.beyond(&FileText::of(&file)),
            Correction {
                album_artist: Some("Other".into()),
                year: Some(None),
                ..Correction::default()
            }
        );
    }
}
