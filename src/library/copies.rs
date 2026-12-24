//! The copies of music the app made for itself (Android: a file of a cloud drive or of
//! another app, which cannot be read where it is). They may be the only ones the
//! listener has, in a folder the listener cannot reach.
use super::{Library, lock, tags};
use std::path::{Path, PathBuf};

impl Library {
    /// Of `files` (the app's own copies, named as the library names its files), those
    /// that may go: no song stands for them, and none will. Blocking: reads files.
    ///
    /// That no song stands for a copy says nothing by itself: the library is an empty
    /// one after its database was found damaged and replaced, whether in this run or
    /// in one before it that did not come this far. So a copy that is not known is
    /// taken in here, and only what turns out not to be music, or what the listener
    /// removed from the library, is of no use. A copy that is music and could not be
    /// stored (the database refused it), or that could not be opened, is not among
    /// them: it is tried again at the next start.
    pub fn copies_of_no_use(&self, files: &[PathBuf]) -> Vec<PathBuf> {
        let inner = &self.inner;
        let (mut useless, unknown): (Vec<PathBuf>, Vec<PathBuf>) = files
            .iter()
            .filter(|file| lock(&inner.state).id_of_path(file).is_none())
            .cloned()
            .partition(|file| inner.is_removed(file));
        let taken = self.import_paths(&unknown);
        let no_music = |file: &Path| {
            !tags::has_audio_extension(file)
                || lock(&inner.skipped)
                    .get(file)
                    .is_some_and(|skipped| !skipped.is_temporary())
        };
        let songs = taken.iter().filter(|tracks| !tracks.is_empty()).count();
        if songs > 0 {
            tracing::info!(songs, "copies the library did not know were taken in");
        }
        useless.extend(
            unknown
                .into_iter()
                .zip(taken)
                .filter(|(file, tracks)| tracks.is_empty() && no_music(file))
                .map(|(file, _)| file),
        );
        useless
    }
}
