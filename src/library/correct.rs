//! What the listener corrects of songs' album details in the library: the album, the
//! album artist and the disc number of many songs at once, with what each song had
//! before kept to take it back. The corrections are kept in the app's database and
//! laid over what the files' tags say (`model::Correction`): no music file is ever
//! written to.
use super::{FileAlbum, Library, LibraryError, lock};
use crate::model::{Correction, TrackId};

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

    /// Whether it changes anything.
    pub fn changes(&self) -> bool {
        !matches!(self, FieldChange::Keep)
    }
}

/// A correction of many songs' album details at once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AlbumChange {
    pub album: FieldChange<String>,
    pub album_artist: FieldChange<String>,
    /// `Set(None)`: no disc number.
    pub disc: FieldChange<Option<u32>>,
}

impl AlbumChange {
    /// Whether it changes anything.
    pub fn changes(&self) -> bool {
        self.album.changes() || self.album_artist.changes() || self.disc.changes()
    }

    /// The correction a song has after it, from the one it had (`before`). What
    /// the file says is left to the caller to let go (`Correction::beyond`).
    pub fn applied(&self, before: &Correction) -> Correction {
        Correction {
            album: self.album.applied(before.album.clone()),
            album_artist: self.album_artist.applied(before.album_artist.clone()),
            disc: self.disc.applied(before.disc),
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
}

impl Library {
    /// The album details of a song as its file has them, where the library holds
    /// others (see `model::Correction`); `None` where nothing is corrected.
    pub fn file_album(&self, id: TrackId) -> Option<FileAlbum> {
        lock(&self.inner.state).tracks.get(&id)?.file.clone()
    }

    /// What the listener corrected of a song, if anything.
    pub fn correction(&self, id: TrackId) -> Option<Correction> {
        lock(&self.inner.state).correction(id).cloned()
    }

    /// Corrects the album details of songs in the library (`ids`; songs of media
    /// servers and songs that are not there are passed over) as `change` says.
    /// Nothing is written to their files. What is set to what a song's file says is
    /// no correction for that song. All of them or none: `Err` when the database
    /// would not take it. Blocking.
    pub fn correct(
        &self,
        ids: &[TrackId],
        change: &AlbumChange,
    ) -> Result<Corrected, LibraryError> {
        let wanted: Vec<(TrackId, Correction, Correction)> = {
            let state = lock(&self.inner.state);
            ids.iter()
                .filter(|id| !Library::is_remote(**id))
                .filter_map(|&id| {
                    let file = state.tracks.get(&id)?.as_file();
                    let before = state.correction(id).cloned().unwrap_or_default();
                    let after = change.applied(&before).beyond(
                        &file.album,
                        &file.album_artist,
                        file.disc_no,
                    );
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
            });
        }
        let rows: Vec<(TrackId, Correction)> = wanted
            .iter()
            .map(|(id, _, after)| (*id, after.clone()))
            .collect();
        self.write_corrections(&rows)?;
        tracing::info!(songs = rows.len(), "album details corrected in the library");
        Ok(Corrected {
            before: wanted
                .into_iter()
                .map(|(id, before, _)| (id, before))
                .collect(),
            album_key: album_key(self),
        })
    }

    /// Takes corrections back: each song has the correction it had before
    /// (`Corrected::before`). Blocking.
    pub fn restore_corrections(&self, corrected: &Corrected) -> Result<(), LibraryError> {
        self.write_corrections(&corrected.before)
    }

    /// Writes corrections to the database, and lays them over the songs in memory.
    fn write_corrections(&self, rows: &[(TrackId, Correction)]) -> Result<(), LibraryError> {
        let flags = lock(&self.inner.db).set_corrections(rows)?;
        {
            let mut state = lock(&self.inner.state);
            for ((id, correction), flag) in rows.iter().zip(flags) {
                if flag.is_some() {
                    state.set_correction(*id, Some(correction.clone()), flag);
                }
            }
        }
        self.inner.publish();
        Ok(())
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
            disc: None,
        };
        let change = AlbumChange {
            album: FieldChange::Set("New".into()),
            album_artist: FieldChange::FromFile,
            disc: FieldChange::Set(Some(2)),
        };
        assert_eq!(
            change.applied(&before),
            Correction {
                album: Some("New".into()),
                album_artist: None,
                disc: Some(Some(2)),
            }
        );
        assert_eq!(AlbumChange::default().applied(&before), before);
        assert!(!AlbumChange::default().changes() && change.changes());
        // What the file says already is no correction.
        let set = Correction {
            album: Some("Same".into()),
            album_artist: Some("Other".into()),
            disc: Some(None),
        };
        assert_eq!(
            set.beyond("Same", "Band", None),
            Correction {
                album: None,
                album_artist: Some("Other".into()),
                disc: None,
            }
        );
    }
}
