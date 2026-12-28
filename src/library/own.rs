//! Files the app itself brings into a music folder and takes out of it (music of a
//! network folder that is kept on the device: see `app::keep`). The library is told at
//! once, and does not have to find out: a phone watches no folder, and a scan that finds
//! every file of a folder gone takes its drive to be away.
use super::{Library, cue, lock, resolved};
use crate::model::TrackId;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

impl Library {
    /// The app has put these files into music folders of the library: their folders are
    /// scanned. One that was removed from the library before is taken in again.
    pub fn files_came(&self, files: &[PathBuf]) {
        let files = self.spelled(files);
        let named: HashSet<&Path> = files.iter().map(|(file, _)| file.as_path()).collect();
        self.inner
            .forget_removed(|path| named.contains(cue::backing_file(path)));
        let mut dirs: BTreeMap<i64, BTreeSet<PathBuf>> = BTreeMap::new();
        for (file, root) in &files {
            if let (Some(root), Some(dir)) = (root, file.parent()) {
                dirs.entry(*root).or_default().insert(dir.to_path_buf());
            }
        }
        for (root, dirs) in dirs {
            self.inner
                .scan
                .request_root(&self.inner.counters, root, Some(dirs));
        }
    }

    /// The app has deleted these files. Their songs leave the library; those with a
    /// heart or in a playlist stay as missing ones, and are themselves again when the
    /// files come back.
    pub fn files_went(&self, files: &[PathBuf]) {
        let files = self.spelled(files);
        let named: HashSet<&Path> = files.iter().map(|(file, _)| file.as_path()).collect();
        let songs: Vec<(TrackId, bool)> = {
            let state = lock(&self.inner.state);
            state
                .tracks
                .values()
                .map(|entry| &entry.track)
                .filter(|track| named.contains(cue::backing_file(&track.path)))
                .map(|track| (track.id, false))
                .collect()
        };
        // (Asked of the disk after all: a file that was written anew since is there.)
        let songs: Vec<(TrackId, bool)> = songs
            .into_iter()
            .filter(|(id, _)| {
                self.track(*id)
                    .is_some_and(|track| !cue::backing_file(&track.path).exists())
            })
            .collect();
        if songs.is_empty() {
            return;
        }
        self.inner.retire_missing(&songs, &AtomicBool::new(false));
        self.inner.reload_playlists();
        self.inner.publish();
    }

    /// Files as the library spells them, each with its music folder. (A file that is
    /// gone, and its folder, are named by the nearest folder that is there.)
    fn spelled(&self, files: &[PathBuf]) -> Vec<(PathBuf, Option<i64>)> {
        let mut folders: BTreeMap<&Path, Option<PathBuf>> = BTreeMap::new();
        for folder in files.iter().filter_map(|file| file.parent()) {
            folders.entry(folder).or_insert_with(|| {
                folder.ancestors().find_map(|above| {
                    let rest = folder.strip_prefix(above).ok()?;
                    let real = resolved(above).ok()?;
                    Some(real.join(rest).components().collect())
                })
            });
        }
        let state = lock(&self.inner.state);
        files
            .iter()
            .filter_map(|file| {
                let folder = folders.get(file.parent()?)?.as_ref()?;
                Some(state.library_path(&folder.join(file.file_name()?)))
            })
            .collect()
    }
}
