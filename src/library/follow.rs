//! A music folder that was moved, followed while the app runs.
//!
//! A linked folder is told by a bookmark, which leads to it wherever it is. Where it
//! has gone while the app did not run, the library follows as it is opened
//! ([`Library::open_following`]). A folder on a drive that is plugged in later is
//! reached only then, and is followed here.
use super::{
    Library, LibraryError, SHEETS_READ_KEY, corrected_album_keys, lock, m3u, note_merged,
    rekey_albums, resolve_dir,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// `path`, which lies in (or is) the folder `before`, as it is with that folder at
/// `now`; `None` for a path elsewhere.
fn moved_with(path: &Path, before: &Path, now: &Path) -> Option<PathBuf> {
    let below = path.strip_prefix(before).ok()?;
    // (Joined with nothing, a path would end in a separator.)
    Some(if below.as_os_str().is_empty() {
        now.to_path_buf()
    } else {
        now.join(below)
    })
}

impl Library {
    /// Follows the music folder `before`, which has been moved or renamed, to `now`:
    /// its songs keep what the listener did with them, and are read where they are.
    /// Albums that have another key by it (one without an album artist is told by its
    /// folder) are told by [`Library::take_albums_gone`]. Blocking.
    ///
    /// Nothing is changed if this fails: where `before` is no music folder, where
    /// nothing is at `now`, where the library knows that place already (by itself, or
    /// as a part of another music folder), or where the database would not take it. A
    /// song that was opened from the new place before this is one with the song that
    /// lay in the folder.
    pub fn follow_folder(&self, before: &Path, now: &Path) -> Result<(), LibraryError> {
        let now = m3u::lexical_normalize(&std::path::absolute(now)?);
        // (Before any lock is taken, as when a folder is added.)
        if !now.is_dir() {
            return Err(LibraryError::NotADirectory);
        }
        let canonical = resolve_dir(&now);
        let inner = &self.inner;
        let (root_id, merged) = {
            let mut db = lock(&inner.db);
            let root_id = {
                let state = lock(&inner.state);
                for root in state.roots.iter().filter(|root| root.path != before) {
                    if root.canonical == canonical || root.path == now {
                        return Err(LibraryError::AlreadyAdded);
                    }
                    if canonical.starts_with(&root.canonical) || now.starts_with(&root.path) {
                        return Err(LibraryError::InsideExistingFolder(root.path.clone()));
                    }
                    if root.canonical.starts_with(&canonical) || root.path.starts_with(&now) {
                        return Err(LibraryError::ContainsExistingFolder(root.path.clone()));
                    }
                }
                state
                    .roots
                    .iter()
                    .find(|root| root.path == before)
                    .map(|root| root.id)
                    .ok_or(LibraryError::NotFound)?
            };
            // A scan that is looking for the folder where it was is told to stop while
            // the database is held (as when a folder is removed): its batches look at
            // that under the same lock, and none is written after this.
            inner.scan.cancel_root(root_id);
            let (followed, rows) = db.whole(|db| {
                let corrected = corrected_album_keys(db)?;
                let followed = db.follow_folder(before, &now, &canonical, SHEETS_READ_KEY)?;
                if followed.paths == 0 {
                    return Err(LibraryError::NotFound);
                }
                rekey_albums(db, &corrected)?;
                Ok((followed, db.load_tracks()?))
            })?;
            let mut state = lock(&inner.state);
            let mut left = Vec::new();
            for &(gone, keep) in &followed.merged {
                note_merged(inner, gone, keep);
                left.extend(state.remove(gone).map(|song| (song.album_key, keep)));
            }
            for row in rows {
                if row.track.root_id == Some(root_id) {
                    state.insert_stored(row);
                }
            }
            for (album, keep) in left {
                if let Some(now) = state.tracks.get(&keep).map(|song| song.track.album_key) {
                    state.album_moved(album, now);
                }
            }
            // (The links in it are met again by the scan, at their new place.)
            state.links.retain(|link| link.root_id != root_id);
            if let Some(root) = state.root_mut(root_id) {
                root.path.clone_from(&now);
                root.canonical = canonical;
                root.online = true;
            }
            let moved = followed.paths;
            tracing::info!(root_id, moved, "a music folder was moved: it is followed");
            (root_id, !followed.merged.is_empty())
        };
        {
            let mut removed = lock(&inner.removed);
            *removed = std::mem::take(&mut *removed)
                .into_iter()
                .map(|path| moved_with(&path, before, &now).unwrap_or(path))
                .collect();
        }
        {
            let mut sheets = lock(&inner.sheets_read);
            *sheets = std::mem::take(&mut *sheets)
                .into_iter()
                .map(|(key, record)| {
                    let at = moved_with(Path::new(&key), before, &now);
                    (at.map_or(key, |at| super::scan::sheet_key(&at)), record)
                })
                .collect();
        }
        inner.sheets_dirty.store(true, Ordering::Release);
        inner.save_links();
        inner.scan.request_root(&inner.counters, root_id, None);
        self.poke_watcher();
        // (A folder without a song in the library changes no track: it counts as a
        // change all the same.)
        inner.folders_changed();
        if merged {
            inner.reload_playlists();
        }
        inner.publish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_moves_with_the_folder_it_lies_in() {
        let (before, now) = (Path::new("/Volumes/x/music"), Path::new("/Volumes/x/songs"));
        let moved = |path: &str| moved_with(Path::new(path), before, now);
        assert_eq!(
            moved("/Volumes/x/music/a/1.flac"),
            Some(PathBuf::from("/Volumes/x/songs/a/1.flac"))
        );
        let itself = moved("/Volumes/x/music").unwrap();
        assert_eq!(itself.as_os_str(), "/Volumes/x/songs");
        // A folder whose name begins alike is another one.
        assert_eq!(moved("/Volumes/x/music 2/a.flac"), None);
        assert_eq!(moved("/Volumes/y/a.flac"), None);
    }
}
