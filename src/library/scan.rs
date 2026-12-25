//! Background scanning of music folders.
//!
//! One scan thread takes requests from a coalescing queue. A scan of a folder runs
//! three stages connected by bounded channels: a directory walker, up to four tag
//! readers, and the scan thread itself as the single database writer (batched). Files
//! whose size and mtime are unchanged are not read again.
//!
//! At the end of a scan, tracks whose files were not seen are handled according to the
//! policy in docs/ARCHITECTURE.md ("누락·분리"): relink to a moved file if one matches,
//! keep as unavailable if the user refers to the track, otherwise remove from the
//! library. Files are never modified or deleted.
//!
//! Removing a track from the library is the one destructive thing a scan does, so it
//! only happens on positive evidence:
//! - the directory walk saw everything it may see: a directory that could not be read
//!   (an I/O error, a listing that broke off) makes the scan incomplete, and an
//!   incomplete scan removes and marks nothing. A directory the scan is not let into
//!   ("permission denied": some are closed for good) is passed by, and nothing is
//!   concluded about what the library has below it;
//! - the file itself is confirmed absent ("not found", not "permission denied");
//! - the folder is demonstrably the folder we know: at least one known file is still
//!   there, or was found again in it under a new name. A folder path that exists but
//!   holds none of the known files (a stale mount point, a recreated directory) is
//!   treated like an offline folder: its tracks become unavailable and none is
//!   removed. (A copy of one of its songs in another music folder shows nothing about
//!   it.) That file has to be there when the scan concludes, after the others were
//!   found gone: a drive can go in the middle of a walk, and what the walk saw before
//!   that shows nothing about what it did not come to.
use super::tags::{self, FileTags, ReadError};
use super::{FollowedLink, Inner, State, art, lock, unix_now};
use crate::model::{Track, TrackId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};
use walkdir::WalkDir;

/// Rows per database transaction.
const BATCH_ROWS: usize = 200;
/// A partial batch is written after this long without new results.
const BATCH_MAX_WAIT: Duration = Duration::from_millis(250);
/// Default minimum time between snapshot rebuilds while a scan is running.
pub(crate) const PUBLISH_INTERVAL: Duration = Duration::from_millis(500);
/// How many publish intervals (ten seconds as the app has them) pass between two saves of
/// the list of songs that are still to be read again, while a scan reads them.
const OWED_SAVE_EVERY: u32 = 20;
/// Capacity of the walker → reader and reader → writer channels.
const CHANNEL_CAPACITY: usize = 256;
const MAX_TAG_READERS: usize = 4;
/// Relinks (and artwork updates) written per database lock hold.
const SMALL_CHUNK: usize = 50;
/// The system's error for a link that leads in a circle (`std::io::ErrorKind` has no
/// stable name for it): "too many levels of symbolic links", 40 on Linux, 62 on macOS
/// and the BSDs; on Windows, for junctions as well, `ERROR_CANT_RESOLVE_FILENAME`.
const ELOOP: i32 = if cfg!(windows) {
    1921
} else if cfg!(any(target_os = "linux", target_os = "android")) {
    40
} else {
    62
};
/// How long a newly added track remains a candidate for taking over the row of a file
/// that goes missing afterwards.
const RELINK_WINDOW: Duration = Duration::from_secs(120);
/// Upper bound of remembered recently added tracks.
const RELINK_MEMORY: usize = 20_000;
/// How many other tracks of a folder are looked at to tell whether the folder is alive.
const LIVENESS_SAMPLE: usize = 8;

/// Progress counters of the current scan session (reset when a session starts).
#[derive(Default)]
pub(crate) struct Counters {
    pub files_found: AtomicU64,
    pub files_done: AtomicU64,
    pub tracks_added: AtomicU64,
    pub tracks_updated: AtomicU64,
    pub unsupported: AtomicU64,
    pub errors: AtomicU64,
}

/// The counters of a scan session as it ended (see `Next::Idle`).
struct Totals {
    files: u64,
    added: u64,
    updated: u64,
    unsupported: u64,
    errors: u64,
}

impl Counters {
    fn totals(&self) -> Totals {
        Totals {
            files: self.files_found.load(Ordering::Relaxed),
            added: self.tracks_added.load(Ordering::Relaxed),
            updated: self.tracks_updated.load(Ordering::Relaxed),
            unsupported: self.unsupported.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }

    fn reset(&self) {
        for counter in [
            &self.files_found,
            &self.files_done,
            &self.tracks_added,
            &self.tracks_updated,
            &self.unsupported,
            &self.errors,
        ] {
            counter.store(0, Ordering::Relaxed);
        }
    }
}

/// A queued scan. `root_id == None` checks individually registered files.
struct Job {
    root_id: Option<i64>,
    /// Scan the whole folder (otherwise only `dirs`).
    full: bool,
    dirs: BTreeSet<PathBuf>,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<Job>,
    /// Root of the running job and its cancel flag.
    current: Option<(Option<i64>, Arc<AtomicBool>)>,
    current_root: Option<PathBuf>,
    /// True from the first request until the queue runs empty.
    running: bool,
    stopped: bool,
}

/// Coalescing queue of scan requests, served by the scan thread.
#[derive(Default)]
pub(crate) struct ScanQueue {
    state: Mutex<QueueState>,
    changed: Condvar,
    /// What was read since the folders' last recorded scans (see [`ReadAs`]).
    read_as: ReadAs,
}

/// When a file's entry on the disk last changed (its `ctime`): seconds, and the
/// fraction of that second in nanoseconds.
type EntryTime = (i64, i64);

/// How many files [`ReadAs`] remembers at most.
const READ_AS_MEMORY: usize = 20_000;

/// The files the library read in this run whose entry on the disk had changed since
/// the last recorded scan of their music folder, each with the time its entry bore
/// when it was read.
///
/// A whole scan reads again what changed since the one before (`changed_since`), and
/// would read these once more for the change they were read for: a file taken in by a
/// scan of its folder alone (every file the watcher reports) or opened by hand. While
/// its entry is exactly as it was then, it need not be. Not kept from run to run: the
/// first whole scan of the next run reads such a file once more.
#[derive(Default)]
struct ReadAs {
    /// What was read and is not in the library yet: a reading counts once it is stored
    /// (one that could not be stored is made again).
    pending: Mutex<HashMap<PathBuf, EntryTime>>,
    stored: Mutex<HashMap<PathBuf, EntryTime>>,
}

impl ReadAs {
    /// Notes that `path` was read while its entry was of `at`.
    fn read(&self, path: &Path, at: Option<EntryTime>) {
        let Some(at) = at else {
            return;
        };
        // A time without a fraction is that of a disk that keeps whole seconds: a
        // change later in the same second would bear it too, and could not be told.
        if at.1 == 0 {
            return;
        }
        let mut pending = lock(&self.pending);
        // (Full of readings that were never stored: it is only a saving, and starts
        // anew.)
        if pending.len() >= READ_AS_MEMORY {
            pending.clear();
        }
        pending.insert(path.to_path_buf(), at);
    }

    /// What was read of `path` is in the library. `since` is when the last recorded
    /// scan of its music folder began: only a change after that is asked about.
    fn stored(&self, path: &Path, since: Option<i64>) {
        let Some(at) = lock(&self.pending).remove(path) else {
            return;
        };
        if since.is_none_or(|since| at.0 <= since) {
            return;
        }
        let mut stored = lock(&self.stored);
        // (Full of what nobody asked about again, a folder that left the library, say.)
        if stored.len() >= READ_AS_MEMORY && !stored.contains_key(path) {
            stored.clear();
        }
        stored.insert(path.to_path_buf(), at);
    }

    /// Whether `path` was read, and is in the library, as of an entry of `at`.
    #[cfg(unix)]
    fn is_as_read(&self, path: &Path, at: EntryTime) -> bool {
        lock(&self.stored).get(path) == Some(&at)
    }

    /// Forgets what a scan of the folder at `root`, recorded as of `since`, makes
    /// needless: what changed up to then is not asked about any more.
    fn forget_until(&self, root: &Path, since: i64) {
        lock(&self.stored).retain(|path, at| at.0 > since || !path.starts_with(root));
    }
}

/// When the entry of the file at `path` last changed, where the system keeps that.
fn entry_time(path: &Path) -> Option<EntryTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path)
            .ok()
            .map(|meta| (meta.ctime(), meta.ctime_nsec()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

impl ScanQueue {
    /// Tells that the file at `path`, read a moment ago (`read_file`), is in the
    /// library as it was read (see [`ReadAs`]).
    pub(crate) fn note_stored(&self, state: &State, path: &Path) {
        let since = state
            .root_containing(path)
            .and_then(|root| root.last_scan_at);
        self.read_as.stored(path, since);
    }

    /// Queues a scan of a music folder: of the whole folder when `dirs` is `None`,
    /// otherwise of the given directories. Requests for a folder that is already queued
    /// are merged; a request for the folder being scanned right now runs afterwards.
    pub(crate) fn request_root(
        &self,
        counters: &Counters,
        root_id: i64,
        dirs: Option<BTreeSet<PathBuf>>,
    ) {
        self.request(counters, Some(root_id), dirs);
    }

    /// Queues a check of the individually registered files.
    pub(crate) fn request_loose(&self, counters: &Counters) {
        self.request(counters, None, None);
    }

    fn request(&self, counters: &Counters, root_id: Option<i64>, dirs: Option<BTreeSet<PathBuf>>) {
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        if !state.running {
            state.running = true;
            counters.reset();
        }
        let full = dirs.is_none();
        let dirs = dirs.unwrap_or_default();
        match state.pending.iter_mut().find(|job| job.root_id == root_id) {
            Some(job) => {
                job.full |= full;
                job.dirs.extend(dirs);
            }
            None => state.pending.push_back(Job {
                root_id,
                full,
                dirs,
            }),
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Drops queued scans of a folder and cancels the running one if it is for it.
    pub(crate) fn cancel_root(&self, root_id: i64) {
        let mut state = lock(&self.state);
        state.pending.retain(|job| job.root_id != Some(root_id));
        if let Some((current, cancel)) = &state.current
            && *current == Some(root_id)
        {
            cancel.store(true, Ordering::Relaxed);
        }
        drop(state);
        // Wake the scan thread so it can notice that the queue may now be empty.
        self.changed.notify_all();
    }

    /// Cancels everything and makes the scan thread exit.
    pub(crate) fn stop(&self) {
        let mut state = lock(&self.state);
        state.stopped = true;
        state.pending.clear();
        if let Some((_, cancel)) = &state.current {
            cancel.store(true, Ordering::Relaxed);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// `(running, folder being scanned)`.
    pub(crate) fn status(&self) -> (bool, Option<PathBuf>) {
        let state = lock(&self.state);
        (state.running, state.current_root.clone())
    }

    /// Blocks until no scan is running or queued. Returns false on timeout.
    pub(crate) fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = lock(&self.state);
        while state.running && !state.stopped {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

enum Next {
    Job(Job, Arc<AtomicBool>),
    /// The queue ran empty: the session is over, with these counts.
    Idle(Totals),
    Stop,
}

/// Body of the scan thread.
pub(crate) fn run_scan_thread(inner: Arc<Inner>) {
    // When the files whose print could not be made for want of opening them are asked
    // again (see `fill_prints`).
    let mut prints_again: Option<Instant> = None;
    loop {
        let next = {
            let mut state = lock(&inner.scan.state);
            loop {
                if state.stopped {
                    state.running = false;
                    break Next::Stop;
                }
                if let Some(job) = state.pending.pop_front() {
                    let cancel = Arc::new(AtomicBool::new(false));
                    state.current = Some((job.root_id, Arc::clone(&cancel)));
                    break Next::Job(job, cancel);
                }
                if state.running {
                    // The queue ran empty (or its last request was cancelled). The
                    // counts are read while the queue is held: a request that comes
                    // from now on begins a session of its own, and sets them to zero.
                    state.running = false;
                    break Next::Idle(inner.counters.totals());
                }
                state = inner
                    .scan
                    .changed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        match next {
            Next::Stop => {
                inner.scan.changed.notify_all();
                return;
            }
            Next::Idle(Totals {
                files,
                added,
                updated,
                unsupported,
                errors,
            }) => {
                // On a phone the folders are looked through again every half minute
                // (see `watch`): a look that brought nothing is not worth a line.
                if crate::platform::PHONE && added == 0 && updated == 0 {
                    tracing::debug!(files, unsupported, errors, "library scan finished");
                } else {
                    tracing::info!(
                        files,
                        added,
                        updated,
                        unsupported,
                        errors,
                        "library scan finished"
                    );
                }
                // Covers that could not be regenerated may be available now.
                lock(&inner.art_jobs).failed.clear();
                inner.scan.changed.notify_all();
                inner.notify();
                // The prints of what came, changed or is there again (and, the first
                // time, of the whole library), until a scan is asked for: it goes
                // first. Whoever writes such files says so (`Inner::prints_due`); the
                // mark is taken before the pass, so that one set while it runs (a file
                // opened by hand meanwhile) is kept for the next.
                let again = prints_again.is_some_and(|at| Instant::now() >= at);
                if inner.prints_due.swap(false, Ordering::AcqRel) || again {
                    let pass = fill_prints(&inner, &|| {
                        let state = lock(&inner.scan.state);
                        state.stopped || !state.pending.is_empty()
                    });
                    match pass {
                        PrintsPass::Through => prints_again = None,
                        PrintsPass::LeftSome => {
                            prints_again = Some(Instant::now() + READ_AGAIN_AFTER);
                        }
                        PrintsPass::Stopped => inner.prints_due.store(true, Ordering::Release),
                    }
                }
            }
            Next::Job(job, cancel) => {
                // A panic in a scan must not leave the queue marked as running forever
                // (nor kill the thread): it is contained, logged and counted, and the
                // normal bookkeeping below runs either way.
                let outcome = catch_unwind(AssertUnwindSafe(|| match job.root_id {
                    Some(root_id) => {
                        let root_path = lock(&inner.state).root(root_id).map(|r| r.path.clone());
                        if let Some(root_path) = root_path {
                            lock(&inner.scan.state).current_root = Some(root_path.clone());
                            inner.notify();
                            scan_root(&inner, root_id, &root_path, job.full, job.dirs, &cancel);
                        }
                    }
                    None => scan_loose(&inner, &cancel),
                }));
                if outcome.is_err() {
                    tracing::error!("a library scan failed unexpectedly and was abandoned");
                    inner.counters.errors.fetch_add(1, Ordering::Relaxed);
                    // Show whatever the scan had committed before it failed.
                    inner.publish();
                }
                let mut state = lock(&inner.scan.state);
                state.current = None;
                state.current_root = None;
            }
        }
    }
}

/// How many files' prints are written to the database at a time.
const PRINT_BATCH: usize = 200;

/// How a pass over the files without a print ended (see [`fill_prints`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrintsPass {
    /// It came through all of them: each has its print, or waits for a scan (see
    /// `fill_prints`), which marks the prints as due again.
    Through,
    /// It came through, and left files that could not be opened just now. Nothing
    /// tells when they can be: they are asked again after a while.
    LeftSome,
    /// It was stopped, or could not go on: the rest is still to be done.
    Stopped,
}

/// Makes the prints (`audio::decoder::sound_print`) of the files that have none of
/// the state they are in, and tells how far it got (`stop` is asked before every
/// file). A file that changed since its track was read is left for the scan that
/// reads it again; a file no print can be made of is recorded as such, and not tried
/// again until it changes; a file that cannot be opened at the moment (no right to
/// read it, a share that does not answer) is not recorded, and is why the pass ends
/// as [`PrintsPass::LeftSome`].
pub(crate) fn fill_prints(inner: &Inner, stop: &dyn Fn() -> bool) -> PrintsPass {
    let mut after: TrackId = 0;
    let mut left_some = false;
    loop {
        let wanted = match lock(&inner.db).tracks_without_print(after, PRINT_BATCH) {
            Ok(wanted) => wanted,
            Err(err) => {
                tracing::warn!(%err, "could not list the files without a print");
                return PrintsPass::Stopped;
            }
        };
        let Some(last) = wanted.last().map(|(id, ..)| *id) else {
            return if left_some {
                PrintsPass::LeftSome
            } else {
                PrintsPass::Through
            };
        };
        let mut rows = Vec::with_capacity(wanted.len());
        let mut stopped = false;
        for (id, path, of_mtime, of_size) in wanted {
            if stop() {
                stopped = true;
                break;
            }
            let print = if super::cue::resolve(&path).is_some() {
                None // a stretch of a file that many tracks share
            } else {
                let as_read = fs::metadata(&path)
                    .is_ok_and(|meta| meta.len() == of_size && mtime_ns(&meta) == of_mtime);
                // (Changed, or not to be looked at: the scan that reads it again, or
                // finds it there again, has its print made.)
                if !as_read {
                    continue;
                }
                // (Nor is a file that cannot be opened at the moment recorded as one
                // without a print: it is asked again another time.)
                if fs::File::open(&path).is_err() {
                    left_some = true;
                    continue;
                }
                crate::audio::decoder::sound_print(&path)
            };
            rows.push((id, of_mtime, of_size, print));
        }
        if let Err(err) = lock(&inner.db).set_prints(&rows) {
            tracing::warn!(%err, "could not store prints");
            return PrintsPass::Stopped;
        }
        if stopped {
            return PrintsPass::Stopped;
        }
        after = last;
    }
}

/// A file the walker wants read.
struct Work {
    path: PathBuf,
    size: u64,
    mtime_ns: i64,
    /// For a CUE sheet (`path`): what its tracks are read from. They are read together.
    sheet: Option<SheetWork>,
}

/// A CUE sheet to read (see [`Work`]); `mtime_ns` of its `Work` is the audio file's.
struct SheetWork {
    audio: PathBuf,
    /// The state of the sheet itself, recorded once its tracks are in.
    stamp: Stamp,
}

/// The key a sheet is recorded under (see `Inner::sheets_read`).
pub(crate) fn sheet_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A file that was read successfully.
pub(crate) struct ScannedFile {
    pub path: PathBuf,
    /// Music folder the file is stored under (`None`: individually registered).
    pub root_id: Option<i64>,
    pub size: u64,
    pub mtime_ns: i64,
    pub tags: FileTags,
    pub art_id: Option<String>,
    /// `art_id` is an image file in the folder, not a picture embedded in the file.
    pub art_from_folder: bool,
}

enum Outcome {
    Read(Box<ScannedFile>),
    /// An unchanged file whose row needs its availability or folder fixed.
    Touch(TrackId),
    /// A CUE sheet's tracks were read (sent after them): once they are in, the sheet is
    /// recorded as read at `mtime` (see `Inner::sheets_read`).
    SheetRead {
        key: String,
        record: super::SheetRecord,
        /// The path and state of each file read (the sheet's tracks, or the audio file
        /// alone), all of which have to be in for the record to be kept.
        tracks: Vec<(PathBuf, i64)>,
    },
}

/// What the library already knows about a file in the scanned area.
struct Known {
    id: TrackId,
    size: u64,
    mtime_ns: i64,
    needs_touch: bool,
    /// The tags would be read differently today, or an earlier version may have got
    /// them wrong (see `reads_again`): the file is read again although it has not
    /// changed.
    reread: bool,
    art_id: Option<String>,
    folder_art: bool,
}

#[derive(Default)]
struct WalkResult {
    /// Known paths that still exist on disk.
    encountered: HashSet<PathBuf>,
    /// Known paths whose file changed and was sent to the tag readers.
    reread: HashSet<PathBuf>,
    /// Best cover image candidate per visited directory: `(priority, path)`.
    covers: HashMap<PathBuf, (usize, PathBuf)>,
    /// Directory links that were followed: `(link path, resolved target, what the
    /// link itself says)`.
    links: Vec<(PathBuf, PathBuf, PathBuf)>,
    /// Directories (or entries) the scan was not let into: "permission denied". What
    /// the library has below them was not seen and is left exactly as it is, like what
    /// lies where a scan does not go; the rest of the scanned area is concluded as
    /// usual. Such a directory can be there for good (the system's own at the top of
    /// a drive, another app's on a phone, a folder the listener closed), and must not
    /// keep the folder around it from ever being scanned to the end.
    closed: Vec<PathBuf>,
    /// Number of directories (or entries) that could not be read for another reason
    /// (an I/O error, a listing that broke off): the disk or the share is in trouble.
    /// Whatever is below them was not seen, and with the folder in that state nothing
    /// is concluded from any file's absence.
    unreadable: usize,
    /// Audio files a CUE sheet is for, with the paths of that sheet's tracks: they are
    /// added as the sheet's tracks, not alone.
    covered: HashMap<PathBuf, Vec<PathBuf>>,
    /// Audio files that have their sheet (the first by name that is for them), with
    /// the paths of its tracks: another sheet for the same file is not used. Unlike
    /// `covered`, also a file that is taken in alone because no track of its sheet lies
    /// within it.
    claimed: HashMap<PathBuf, Vec<PathBuf>>,
    /// Known tracks that a sheet's tracks take the place of (a file from before it had
    /// a sheet, the tracks of a second sheet for the same file), with those tracks. They
    /// go once at least one of their replacements is in the library.
    superseded: HashMap<PathBuf, Vec<PathBuf>>,
    /// CUE sheets met by the walk (by `sheet_key`), readable or not.
    sheets: HashSet<String>,
    /// Audio files found that were not known, as (folder, size) keys (see
    /// [`folder_and_size`]): a sheet's file left alone when its sheet went is found again
    /// by its size.
    new_sizes: HashSet<u64>,
    /// The sheets whose audio file the walk examined (by `sheet_key`), as they were
    /// then: the state of the sheet and that of its file. A record that is of this
    /// state says which tracks the sheet has (see `finish_scan`).
    sheet_states: HashMap<String, (Stamp, Stamp)>,
    /// The audio files of sheets that cannot be read just now, as (folder, size) keys
    /// (see `hold_sheet`): such a file is not taken in alone meanwhile.
    held: HashSet<u64>,
    /// Likewise, the files that such sheets have (also one that is taken in alone, no
    /// track of its sheet lying within it): another sheet for it is not used meanwhile.
    held_for_sheet: HashSet<u64>,
    /// Files the walk met whose songs the user removed from the library (see
    /// `Inner::removed`), a few of them: a file the library knew is where it was.
    removed_met: Vec<PathBuf>,
    /// The walk ran to its end (it was not cancelled).
    finished: bool,
}

impl WalkResult {
    /// The walk saw the whole scanned area, but for what it was not let into (see
    /// `closed`).
    fn complete(&self) -> bool {
        self.finished && self.unreadable == 0
    }

    /// Whether `path` lies where the walk was not let in.
    fn is_closed(&self, path: &Path) -> bool {
        self.closed.iter().any(|dir| path.starts_with(dir))
    }

    /// Notes that the walk met `path`, whose song the user removed from the library.
    /// (A few are kept, to be asked about again when the scan concludes.)
    fn met_removed(&mut self, path: &Path) {
        if self.removed_met.len() < LIVENESS_SAMPLE {
            self.removed_met.push(path.to_path_buf());
        }
    }
}

/// Whether the system refused to let us read something (as opposed to failing to).
fn is_denied(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
}

/// Whether the system says that nothing is at a path: no entry of that name ("not
/// found"), or a file on the way where a folder would have to be ("not a directory":
/// a link whose target was a folder once). Either way it is positively not there, as
/// [`file_is_gone`] takes it; an error that keeps a place from being looked at
/// (see [`is_denied`], an I/O error) says no such thing.
fn is_absent(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Notes what the walk of `dir` could not see for `err` (not a file that vanished,
/// nor a link that leads in a circle): a place it is not let into, or part of a folder
/// that cannot be read at all (see `WalkResult::closed` and `unreadable`). `trail` is
/// the directory being listed at each depth of the walk; `asked`, the directories
/// whose entries were already asked for one by one.
fn note_unseen(
    err: &walkdir::Error,
    dir: &Path,
    trail: &[PathBuf],
    asked: &mut HashSet<PathBuf>,
    result: &mut WalkResult,
) {
    if !err.io_error().is_some_and(is_denied) {
        // A directory that cannot be listed, a listing that broke off, a link that
        // cannot be followed: with or without a path, what lies behind it was not seen.
        tracing::debug!(%err, "part of the folder could not be read");
        result.unreadable += 1;
        return;
    }
    tracing::debug!(%err, "part of the folder is closed to the scan");
    // A directory we may not list, a link we may not follow.
    if let Some(path) = err.path() {
        result.closed.push(path.to_path_buf());
        return;
    }
    // The walk does not say what it was not let into (a link to a directory that is
    // closed; on Windows any such directory): something in the directory it is
    // listing. Its entries are asked one by one; if none of them turns out to be
    // closed, the whole directory counts as not seen.
    let Some(listed) = err.depth().checked_sub(1).and_then(|at| trail.get(at)) else {
        result.closed.push(dir.to_path_buf());
        return;
    };
    if asked.insert(listed.clone()) {
        match closed_entries_of(listed) {
            Some(closed) => result.closed.extend(closed),
            None => result.closed.push(listed.clone()),
        }
    }
}

/// The entries of `dir` that the scan is not let into: directories (or links to
/// them) that cannot be listed for want of permission, and entries that may not even
/// be examined. For an error of the walk that does not say which entry of `dir` it is
/// about. `None` when none is found (or `dir` cannot be listed again): the caller
/// then takes all of `dir` as not seen.
fn closed_entries_of(dir: &Path) -> Option<Vec<PathBuf>> {
    let mut closed = Vec::new();
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                if fs::read_dir(&path).is_err_and(|err| is_denied(&err)) {
                    closed.push(path);
                }
            }
            Ok(_) => {}
            Err(err) if is_denied(&err) => closed.push(path),
            Err(_) => {}
        }
    }
    (!closed.is_empty()).then_some(closed)
}

/// A file that was looked at and not added.
#[derive(Clone, Copy)]
pub(crate) struct Skipped {
    size: u64,
    mtime_ns: i64,
    unsupported: bool,
    /// The file itself could not be opened (no right to read it, a share that did
    /// not answer): what is wrong may be put right without the file changing, so it
    /// is read again after a while, and by every scan the listener asks for. A file
    /// that opened and is damaged is not read again while it is the same file.
    temporary: bool,
    at: std::time::Instant,
}

/// After this long a file that could not be read is read again by any scan.
const READ_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(600);

impl Skipped {
    /// Whether what kept it out may be put right without the file changing.
    pub(crate) fn is_temporary(&self) -> bool {
        self.temporary
    }
}

/// Per-scan memo of the cover image found in each folder.
pub(crate) type FolderArt = Mutex<HashMap<PathBuf, Option<String>>>;

/// What tells whether a file is as it was: its modification time and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) mtime_ns: i64,
    pub(crate) size: u64,
}

impl Stamp {
    pub(crate) fn of(meta: &fs::Metadata) -> Self {
        Stamp {
            mtime_ns: mtime_ns(meta),
            size: meta.len(),
        }
    }
}

pub(crate) fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// True for a link inside a music folder that would take the scan out into far more
/// than music: one that leads to the folder itself or above it, to the home folder or
/// above it, or to the top of the disk. Such a link (they come in archives: `extras ->
/// /`) is not followed. Links to other folders, the usual way to keep part of a
/// collection on another drive, are.
pub(crate) fn link_leads_too_far(target: &Path, root: &Path, home: Option<&Path>) -> bool {
    target.parent().is_none()
        || root.starts_with(target)
        || home.is_some_and(|home| home.starts_with(target))
}

/// Whether the file's entry changed on the disk after `since` (Unix seconds): its
/// contents, or what is kept about it. A tagger that keeps the file's time as it was
/// leaves the size and the time the same, and only this tells of the new tags.
/// (Windows keeps no such time: there such an edit is seen when the time changes.)
///
/// `since` is when the last whole scan that was recorded began (see `finish_scan`).
/// Both times are in whole seconds: a change in the very second that scan began
/// counts as seen by it (as it was, unless it came in what was left of that second
/// once the scan had looked at the file).
///
/// Not a change the library has read the file for since, in this run (see
/// [`ReadAs`]): the file at `path` is as it was read then.
fn changed_since(inner: &Inner, path: &Path, meta: &fs::Metadata, since: Option<i64>) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        since.is_some_and(|since| meta.ctime() > since)
            && !inner
                .scan
                .read_as
                .is_as_read(path, (meta.ctime(), meta.ctime_nsec()))
    }
    #[cfg(not(unix))]
    {
        let _ = (inner, path, meta, since);
        false
    }
}

/// True for a link to a folder in a music folder (the one it is in, another one):
/// its songs are scanned where they are, and followed they would be there twice.
pub(crate) fn leads_into_music(target: &Path, music: &[PathBuf]) -> bool {
    music.iter().any(|folder| target.starts_with(folder))
}

/// What decides whether a scan of a music folder follows a link to a directory (see
/// [`link_leads_too_far`] and [`leads_into_music`]).
struct LinkRules {
    /// The music folder as the library spells it, and where that path really leads.
    root: PathBuf,
    canonical_root: PathBuf,
    home: Option<PathBuf>,
    /// Where the music folders are: a link into one of them leads to songs that are
    /// scanned where they are.
    music: Vec<PathBuf>,
}

impl LinkRules {
    fn of(inner: &Inner, root_path: &Path) -> Self {
        Self {
            root: root_path.to_path_buf(),
            canonical_root: super::resolve_dir(root_path),
            home: home_dir(),
            music: lock(&inner.state)
                .roots
                .iter()
                .map(|root| root.canonical.clone())
                .collect(),
        }
    }

    /// Whether a link that leads to the directory `target` is followed.
    fn follows(&self, target: &Path) -> bool {
        if link_leads_too_far(target, &self.canonical_root, self.home.as_deref()) {
            tracing::info!(
                "a link that leads out of the music folder to a parent folder was not followed"
            );
            return false;
        }
        if leads_into_music(target, &self.music) {
            tracing::debug!("a link to music that is scanned where it is was not followed");
            return false;
        }
        true
    }

    /// Whether a scan of the whole music folder comes to `dir`, a directory in it that
    /// is to be scanned alone (the watcher asks for one when something changed in it,
    /// and for a link the moment it is made): not when `dir` is, or lies behind, a
    /// link that the whole scan does not follow, or lies in a folder of the system's
    /// (see [`is_system_folder`]). Scanned alone it would be walked all the same, and
    /// the songs it leads to would be in the library a second time, which no later
    /// scan undoes (their files are there).
    fn whole_scan_comes_to(&self, dir: &Path) -> bool {
        dir.ancestors()
            .take_while(|step| *step != self.root)
            .all(|step| {
                let Ok(meta) = fs::symlink_metadata(step) else {
                    return true;
                };
                if is_system_folder(&meta) {
                    return false;
                }
                if !meta.file_type().is_symlink() {
                    return true;
                }
                match super::resolved(step) {
                    Ok(target) if target.is_dir() => self.follows(&target),
                    // A link to a file, or to nothing: there is nothing to follow.
                    _ => true,
                }
            })
    }
}

fn home_dir() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .and_then(|home| super::resolved(&home).ok())
}

/// The rules by which a file's tags are read (which of them, and how text of old tags
/// is repaired, `legacy`), as a number that goes up when they change what an earlier
/// reading made of a file.
///
/// A library whose files were last read by other rules has its songs listed, all of
/// them since 3, when it is opened (`Inner::text_owed`, see
/// `text_owed_at_open`). Each is read again, though its file has not changed, by
/// whatever comes to the file first and gets the reading into the library: a scan of
/// its folder or of a part of it, the check of the files opened by themselves; in
/// this run or a later one, as the list is kept. So also a song whose file cannot be
/// looked at for now (it lies behind a link whose drive is away), one that could not
/// be opened, and one whose reading could not be written.
///
/// 2: Western words in Latin-1 with two accented letters in a row are no longer made
/// Korean ("CORAÇÃO" was kept as "CORA플O").
///
/// 3: The separate names of a tag with several artists, the composers, the conductor
/// and the work are kept (`model::Credits`), and full names in an APEv2 tag come before
/// those an ID3v1 tag cuts at 30 characters.
///
/// 4: One value of a tag that cannot be read no longer takes the others with it, and
/// dates, numbers and old text are found in more of the forms programs wrote them in
/// (`library::odd_tags`); and the length of a file that does not say it is counted.
pub(super) const TEXT_RULES: &str = "4";

/// The `kv` keys of the rules the library's text was last gone through by, and of the
/// list of the tracks still to be read again for them (their ids, as JSON).
pub(super) const TEXT_RULES_KEY: &str = "text_rules";
pub(super) const TEXT_OWED_KEY: &str = "text_rules_owed";

/// The texts of a track that the rules for old text are about.
fn old_texts(track: &Track) -> [&String; 5] {
    [
        &track.title,
        &track.artist,
        &track.album_artist,
        &track.album,
        &track.genre,
    ]
}

/// Whether the track's file is read again though it has not changed: its text would
/// be read differently today, or it is on the list of those an earlier version read by
/// other rules (`owed`).
fn reads_again(track: &Track, owed: &HashSet<TrackId>) -> bool {
    owed.contains(&track.id)
        || old_texts(track)
            .into_iter()
            .any(|text| tags::would_read_differently(text))
}

/// The note of a file that was found unusable and has not changed since (see
/// [`Skipped`]), unless it is time to try it again: such a file is not read again.
fn found_unusable(inner: &Inner, path: &Path, size: u64, mtime_ns: i64) -> Option<Skipped> {
    lock(&inner.skipped).get(path).copied().filter(|skipped| {
        skipped.size == size
            && skipped.mtime_ns == mtime_ns
            && !(skipped.temporary && skipped.at.elapsed() >= READ_AGAIN_AFTER)
    })
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

/// True for a folder that Windows keeps for itself on a drive, hidden and marked as
/// the system's: the recycle bin, "System Volume Information". What lies in it is not
/// the listener's music (in the bin, the files they threw away), and a scan passes it
/// by as it does a hidden folder. (Elsewhere no folder is marked so.)
#[cfg(windows)]
fn is_system_folder(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN_AND_SYSTEM: u32 = 0x2 | 0x4;
    meta.is_dir() && meta.file_attributes() & HIDDEN_AND_SYSTEM == HIDDEN_AND_SYSTEM
}

#[cfg(not(windows))]
fn is_system_folder(_meta: &fs::Metadata) -> bool {
    false
}

/// True if a scan of the music folder `root` visits `path`: it lies under the folder and
/// no directory or file name on the way is hidden.
pub(crate) fn is_walkable(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .is_ok_and(|relative| !relative.components().any(|c| is_hidden(c.as_os_str())))
}

/// A key for "a file of this size in this folder".
fn folder_and_size(dir: &Path, size: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dir.hash(&mut hasher);
    size.hash(&mut hasher);
    hasher.finish()
}

/// For a sheet's track that has gone: whether what it came from is still where it was —
/// the sheet itself (no longer usable, or without that track), or the audio file it was
/// cut from (now alone, found by its size, which the track recorded). Either shows that
/// the music folder is the one scanned before, not an empty or different drive.
///
/// Asked when the scan concludes, of the folder as it is then: the file the walk found
/// alone has to be there still (see [`is_there_now`]).
fn sheet_left_traces(path: &Path, known: &Known, walk: &WalkResult) -> bool {
    let Some(sheet) = super::cue::sheet_of(path) else {
        return false;
    };
    sheet.is_file()
        || sheet.parent().is_some_and(|dir| {
            walk.new_sizes.contains(&folder_and_size(dir, known.size))
                && holds_file_of_size(dir, known.size)
        })
}

/// Whether the folder `dir` lists a file of `size` bytes at this moment.
fn holds_file_of_size(dir: &Path, size: u64) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file() && meta.len() == size)
        })
    })
}

/// Whether what a walk met at `path` (a file, a sheet's track) is there at this
/// moment: the file, for a sheet's track the sheet.
///
/// What a walk saw is only what was there when it came by. A drive can go in the
/// middle of a walk and leave its mount point behind, empty: everything the walk had
/// not come to yet is "not there" from then on, exactly as if it had been deleted.
/// So a file the walk met shows that the folder is the one the library knows only if
/// it is still there once the others have been found gone.
fn is_there_now(path: &Path) -> bool {
    super::cue::backing_file(path).is_file()
}

/// True if the file is positively there to be played: the file itself, or for a
/// sheet's track a sheet that has that track and the audio file it names. An error
/// that keeps it from being looked at ("permission denied", I/O errors) is not taken
/// for its being there, as [`file_is_gone`] does not take it for its being gone.
pub(super) fn file_is_there(path: &Path) -> bool {
    if let Some(sheet_path) = super::cue::sheet_of(path) {
        let Ok(Some(sheet)) = super::cue::read_checked(sheet_path) else {
            return false;
        };
        let number = super::cue::track_number(path);
        if !sheet.tracks.iter().any(|t| Some(t.number) == number) {
            return false;
        }
        return matches!(
            super::cue::audio_of_checked(sheet_path, &sheet),
            Ok(Some(audio)) if audio.is_file()
        );
    }
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// True if the file is positively known to be absent. "Permission denied", I/O errors
/// and the like are not evidence of absence.
pub(super) fn file_is_gone(path: &Path) -> bool {
    // A sheet's track is gone with its sheet, or when the sheet no longer has it (or
    // its audio file is gone).
    if let Some(sheet_path) = super::cue::sheet_of(path) {
        return match super::cue::read_checked(sheet_path) {
            Err(err) => is_absent(&err),
            // There, but not a usable sheet any more.
            Ok(None) => true,
            Ok(Some(sheet)) => {
                let number = super::cue::track_number(path);
                if !sheet.tracks.iter().any(|t| Some(t.number) == number) {
                    return true;
                }
                match super::cue::audio_of_checked(sheet_path, &sheet) {
                    Ok(Some(audio)) => file_is_gone(&audio),
                    // The sheet names several files now, or its file is gone.
                    Ok(None) => true,
                    // Its file cannot be examined just now.
                    Err(_) => false,
                }
            }
        };
    }
    match fs::metadata(path) {
        Ok(meta) => !meta.is_file(),
        Err(err) => is_absent(&err),
    }
}

/// Reads one file: tags, properties and artwork (cached as a side effect). Parser panics
/// are contained so that one bad file cannot take a scan down.
pub(crate) fn read_file(
    inner: &Inner,
    path: &Path,
    size: u64,
    mtime_ns: i64,
    folder_art: &FolderArt,
) -> Result<ScannedFile, ReadError> {
    inner.tag_reads.fetch_add(1, Ordering::Relaxed);
    // (Taken before the file is read: a change that comes while it is read makes
    // another time of it.)
    let read_as = entry_time(path);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut tags = match tags::read_tags(path, true) {
            Ok(tags) => tags,
            // An oversized or damaged embedded picture must not cost us the track:
            // try again without reading pictures, and if it is the tags themselves
            // that cannot be read, without them (the audio may be perfectly fine).
            Err(ReadError::Failed(_)) => match tags::read_tags(path, false) {
                Ok(tags) => tags,
                Err(ReadError::Failed(_)) => tags::read_without_tags(path)?,
                Err(unsupported) => return Err(unsupported),
            },
            Err(unsupported) => return Err(unsupported),
        };
        let embedded = tags
            .picture
            .take()
            .and_then(|bytes| inner.art.store_embedded(&bytes));
        let art_from_folder = embedded.is_none();
        let art_id = embedded.or_else(|| folder_art_id(inner, path, folder_art));
        Ok(ScannedFile {
            path: path.to_path_buf(),
            root_id: None,
            size,
            mtime_ns,
            tags,
            art_from_folder: art_from_folder && art_id.is_some(),
            art_id,
        })
    }));
    let result =
        result.unwrap_or_else(|_| Err(ReadError::Failed("the tag parser panicked".into())));
    match &result {
        Ok(_) => {
            lock(&inner.skipped).remove(path);
            inner.scan.read_as.read(path, read_as);
        }
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "file skipped");
            lock(&inner.skipped).insert(
                path.to_path_buf(),
                Skipped {
                    size,
                    mtime_ns,
                    unsupported: matches!(err, ReadError::Unsupported(_)),
                    temporary: matches!(err, ReadError::Failed(_)) && fs::File::open(path).is_err(),
                    at: std::time::Instant::now(),
                },
            );
        }
    }
    result
}

fn folder_art_id(inner: &Inner, path: &Path, folder_art: &FolderArt) -> Option<String> {
    let dir = path.parent()?;
    if let Some(known) = lock(folder_art).get(dir) {
        return known.clone();
    }
    let id = art::find_folder_image(dir).and_then(|image| inner.art.store_folder_image(&image));
    lock(folder_art).insert(dir.to_path_buf(), id.clone());
    id
}

/// True for a file with the `.cue` extension.
fn is_sheet(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
}

/// A CUE sheet whose tracks cannot be read just now (the sheet or its audio file cannot
/// be examined; that says nothing about what they hold): what is known of its tracks
/// stays as it is, and the audio file is not taken in alone, or by another sheet,
/// meanwhile. Not knowing which file that is, the walk knows it by its size: the one on
/// record from the sheet's last reading, or else the one its tracks recorded (see
/// `WalkResult::held`).
fn hold_sheet(
    inner: &Inner,
    sheet_path: &Path,
    key: String,
    known: &HashMap<PathBuf, Known>,
    result: &mut WalkResult,
) {
    let record = lock(&inner.sheets_read).get(&key).cloned();
    result.sheets.insert(key);
    let dir = sheet_path.parent();
    // The file stays the sheet's (no other sheet takes it). With no track of the sheet
    // within it, it is in the library alone: then there is nothing to keep out.
    if let (Some(record), Some(dir)) = (&record, dir) {
        let file = folder_and_size(dir, record.audio_size);
        result.held_for_sheet.insert(file);
        if !record.tracks.is_empty() {
            result.held.insert(file);
        }
    }
    for (path, track) in known {
        if super::cue::sheet_of(path) != Some(sheet_path) {
            continue;
        }
        // Only the tracks the reading gave: one that the library merely keeps (it
        // starts beyond the end of the file) says nothing about the file.
        let is_given = record.as_ref().is_none_or(|record| {
            super::cue::track_number(path).is_some_and(|number| record.tracks.contains(&number))
        });
        if !is_given {
            continue;
        }
        result.encountered.insert(path.clone());
        if let (None, Some(dir)) = (&record, dir) {
            let file = folder_and_size(dir, track.size);
            result.held.insert(file);
            result.held_for_sheet.insert(file);
        }
    }
}

/// A CUE sheet met by the walk (see `cue`). It comes before the other entries of its
/// folder, so the audio file it is for is marked as covered before the walk comes to
/// it. Its tracks are taken in (or found unchanged). False when the scan is ending (a
/// channel closed).
fn walk_sheet(
    inner: &Inner,
    sheet_path: &Path,
    known: &HashMap<PathBuf, Known>,
    result: &mut WalkResult,
    work_tx: &SyncSender<Work>,
    out_tx: &SyncSender<Outcome>,
) -> bool {
    let counters = &inner.counters;
    let key = sheet_key(sheet_path);
    let read =
        fs::metadata(sheet_path).and_then(|meta| Ok((meta, super::cue::read_checked(sheet_path)?)));
    let (sheet_meta, sheet) = match read {
        Ok((meta, Some(sheet))) => (meta, sheet),
        // Not a usable sheet (any more): its tracks from before go.
        Ok((_, None)) => return true,
        // Gone since the folder was listed: likewise.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(err) => {
            tracing::debug!(%err, "a CUE sheet could not be read; its tracks are kept");
            hold_sheet(inner, sheet_path, key, known, result);
            return true;
        }
    };
    let audio = match super::cue::audio_of_checked(sheet_path, &sheet) {
        Ok(Some(audio)) => audio,
        // No file for it (any more): its tracks from before go.
        Ok(None) => return true,
        Err(err) => {
            tracing::debug!(%err, "a CUE sheet's file could not be examined; its tracks are kept");
            hold_sheet(inner, sheet_path, key, known, result);
            return true;
        }
    };
    let paths: Vec<PathBuf> = sheet
        .tracks
        .iter()
        .map(|t| super::cue::track_path(sheet_path, t.number))
        .collect();
    // Two sheets for one file: the first (by name) has it, and the other's tracks from
    // before go.
    if let Some(first) = result.claimed.get(&audio) {
        let first = first.clone();
        for path in paths {
            if known.contains_key(&path) {
                result.superseded.insert(path, first.clone());
            }
        }
        return true;
    }
    let audio_meta = match fs::metadata(&audio) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Err(err) => {
            tracing::debug!(%err, "a CUE sheet's file could not be examined; its tracks are kept");
            hold_sheet(inner, sheet_path, key, known, result);
            return true;
        }
    };
    let size = audio_meta.len();
    // The file of a sheet that cannot be read just now (one that comes before this one:
    // its file is known by the size its tracks recorded, see `hold_sheet`): that sheet
    // has it, and this one waits like it, with nothing of its own changed.
    if sheet_path
        .parent()
        .is_some_and(|dir| result.held_for_sheet.contains(&folder_and_size(dir, size)))
    {
        result.sheets.insert(key);
        return true;
    }
    let audio_mtime = mtime_ns(&audio_meta);
    let (sheet_now, audio_now) = (Stamp::of(&sheet_meta), Stamp::of(&audio_meta));
    // Not every track of a sheet is one in the library: those that start beyond the end
    // of the audio are not. The record says how many reading it gave.
    result
        .sheet_states
        .insert(key.clone(), (sheet_now, audio_now));
    let record = lock(&inner.sheets_read).get(&key).cloned();
    let as_read = record.filter(|r| r.is_of(sheet_now, audio_now));
    // No track of it lies within its file (a sheet for a longer rip, or for another
    // disc): the file is taken in alone, as it was when the sheet was read.
    result.claimed.insert(audio.clone(), paths.clone());
    if as_read.as_ref().is_some_and(|r| r.tracks.is_empty()) {
        result.sheets.insert(key);
        return true;
    }
    result.sheets.insert(key.clone());
    result.covered.insert(audio.clone(), paths.clone());
    if known.contains_key(&audio) {
        result.superseded.insert(audio.clone(), paths.clone());
    }
    counters
        .files_found
        .fetch_add(paths.len() as u64, Ordering::Relaxed);
    // A track's state is its stretch of the file (`cue::stretch_stamp`): what was measured
    // of it stays valid when only names in the sheet change. The names are read again
    // when the sheet changed since its tracks were read.
    // Unchanged when the sheet and its file are as they were read, and every track the
    // reading gave is in the library as it was (none was removed meanwhile). A track the
    // reading did not give (it starts beyond the end of the file) is none, whatever the
    // library still holds of it: such a track, kept as unavailable (a favourite), is left
    // alone, neither seen nor brought back.
    let mut unchanged = as_read.is_some();
    let mut tracks = Vec::with_capacity(paths.len());
    for (i, path) in paths.iter().enumerate() {
        let number = sheet.tracks[i].number;
        if as_read
            .as_ref()
            .is_some_and(|record| !record.tracks.contains(&number))
        {
            continue;
        }
        let stamp = super::cue::stretch_stamp(
            audio_mtime,
            sheet.tracks[i].start,
            sheet.tracks.get(i + 1).map(|next| next.start),
        );
        match known.get(path) {
            Some(k) => {
                result.encountered.insert(path.clone());
                unchanged &= k.size == size && k.mtime_ns == stamp && !k.reread;
                tracks.push(k);
            }
            // Removed from the library by the user: not missing, and not a reason to
            // read the sheet again.
            None if inner.is_removed(path) => result.met_removed(path),
            None => unchanged = false,
        }
    }
    if unchanged {
        counters
            .files_done
            .fetch_add(paths.len() as u64, Ordering::Relaxed);
        for k in tracks {
            if k.needs_touch && out_tx.send(Outcome::Touch(k.id)).is_err() {
                return false;
            }
        }
        return true;
    }
    result.reread.extend(
        paths
            .iter()
            .filter(|path| known.contains_key(*path))
            .cloned(),
    );
    // The tracks are counted as done when the sheet has been read.
    counters
        .files_done
        .fetch_add(paths.len().saturating_sub(1) as u64, Ordering::Relaxed);
    let work = Work {
        path: sheet_path.to_path_buf(),
        size,
        mtime_ns: audio_mtime,
        sheet: Some(SheetWork {
            audio,
            stamp: sheet_now,
        }),
    };
    work_tx.send(work).is_ok()
}

/// Reads the tracks of a CUE sheet: the audio file's properties and artwork once, the
/// names and times from the sheet (the file's own tags fill what the sheet leaves out).
///
/// Only what lies within the file: a track that starts beyond its end (a sheet for a
/// longer rip, or for another disc) is none, and one runs at most to the end. A sheet
/// with no track within the file is no sheet for it: the file is read alone, as it is.
pub(crate) fn read_sheet(
    inner: &Inner,
    sheet_path: &Path,
    audio: &Path,
    size: u64,
    mtime_ns: i64,
    folder_art: &FolderArt,
) -> Result<Vec<ScannedFile>, ReadError> {
    let sheet = super::cue::read(sheet_path)
        .ok_or_else(|| ReadError::Failed("the CUE sheet cannot be read".into()))?;
    let image = read_file(inner, audio, size, mtime_ns, folder_art)?;
    let total_ms = image.tags.duration_ms;
    let pick = |a: &str, b: &str| {
        if a.is_empty() {
            b.to_string()
        } else {
            a.to_string()
        }
    };
    let mut tracks = Vec::with_capacity(sheet.tracks.len());
    for (i, track) in sheet.tracks.iter().enumerate() {
        let next = sheet.tracks.get(i + 1).map(|next| next.start);
        let Some(length_ms) = sheet_track_length(track.start, next, total_ms) else {
            continue; // starts beyond the end of the audio
        };
        let mut tags = image.tags.clone();
        tags.title = if track.title.is_empty() {
            format!("Track {:02}", track.number)
        } else {
            track.title.clone()
        };
        tags.artist = pick(
            &track.performer,
            &pick(&sheet.performer, &image.tags.artist),
        );
        tags.album_artist = pick(&sheet.performer, &image.tags.album_artist);
        tags.album = pick(&sheet.title, &image.tags.album);
        tags.track_no = Some(track.number);
        tags.disc_no = sheet.disc.or(image.tags.disc_no);
        tags.year = sheet.year.or(image.tags.year);
        tags.genre = pick(&sheet.genre, &image.tags.genre);
        for text in [
            &mut tags.title,
            &mut tags.artist,
            &mut tags.album_artist,
            &mut tags.album,
            &mut tags.genre,
        ] {
            *text = tags::repaired(std::mem::take(text));
        }
        // (The separate names are those of the file's tag: not of the sheet's text.)
        if tags.artist != image.tags.artist {
            tags.credits.artists.clear();
        }
        if tags.album_artist != image.tags.album_artist {
            tags.credits.album_artists.clear();
        }
        tags.duration_ms = length_ms;
        // The file's own leveling tags are the whole album's.
        let file_gain = &image.tags.replaygain;
        tags.replaygain = crate::model::ReplayGainTags {
            track_gain_db: track.gain_db,
            track_peak: track.peak,
            album_gain_db: sheet
                .album_gain_db
                .or(file_gain.album_gain_db)
                .or(file_gain.track_gain_db),
            album_peak: sheet
                .album_peak
                .or(file_gain.album_peak)
                .or(file_gain.track_peak),
        };
        tracks.push(ScannedFile {
            path: super::cue::track_path(sheet_path, track.number),
            root_id: None,
            size,
            mtime_ns: super::cue::stretch_stamp(
                mtime_ns,
                track.start,
                sheet.tracks.get(i + 1).map(|next| next.start),
            ),
            tags,
            art_id: image.art_id.clone(),
            art_from_folder: image.art_from_folder,
        });
    }
    if tracks.is_empty() {
        return Ok(vec![image]);
    }
    Ok(tracks)
}

/// How long a sheet's track is, in milliseconds, from its start and the next track's
/// (CD frames) and the length of the audio (`0`: not known). `None` when it starts at or
/// beyond the end of the audio: it is no track. It runs at most to the end of the audio;
/// the last track runs to it, and is of unknown length (`0`, as for any file whose
/// length is not known) when that of the audio is.
pub(crate) fn sheet_track_length(start: u64, next: Option<u64>, total_ms: u64) -> Option<u64> {
    let start_ms = super::cue::frames_to_ms(start);
    let end_ms = match next {
        Some(next) if total_ms > 0 => super::cue::frames_to_ms(next).min(total_ms),
        Some(next) => super::cue::frames_to_ms(next),
        None if total_ms > 0 => total_ms,
        None => return Some(0),
    };
    (end_ms > start_ms).then(|| end_ms - start_ms)
}

/// A path's spelling without what a disk may not tell apart: the case of its letters
/// and the form of its composed letters. Paths that fold alike may name one file
/// (whether they do is for [`same_file`] to say).
pub(super) fn folded_spelling(path: &Path) -> String {
    use unicode_normalization::UnicodeNormalization;
    path.to_string_lossy()
        .nfc()
        .collect::<String>()
        .to_lowercase()
}

/// Paths in the spelling the disk has for them (they were met by a walk, which takes
/// its names from the listing of each folder), by their folded spelling: what a path
/// under which a file merely answers may be another spelling of.
///
/// What the system says a path "really" is does not tell this everywhere: a Mac and
/// Windows answer with the disk's own spelling, Linux and Android (whose shared
/// storage does not tell the cases apart) with the path as it was asked for; and a
/// sheet's track is no file to ask about at all.
#[derive(Default)]
pub(super) struct Spellings(HashMap<String, Vec<PathBuf>>);

impl Spellings {
    pub(super) fn of<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut spellings: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in paths {
            spellings
                .entry(folded_spelling(path))
                .or_default()
                .push(path.to_path_buf());
        }
        Spellings(spellings)
    }

    /// The paths that are `path` spelled otherwise (never `path` itself).
    pub(super) fn others_of<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Path> {
        self.0
            .get(&folded_spelling(path))
            .into_iter()
            .flatten()
            .map(PathBuf::as_path)
            .filter(move |other| *other != path)
    }
}

/// Whether two paths name one file: both answer, and with the same file. (Two names
/// that differ only in the case of their letters are one file on one disk and two on
/// another.)
pub(super) fn same_file(one: &Path, other: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(one), fs::metadata(other)) {
            (Ok(one), Ok(other)) => one.dev() == other.dev() && one.ino() == other.ino(),
            _ => false,
        }
    }
    // (Windows gives one path for a file, in the disk's spelling, under every
    // spelling the file answers to.)
    #[cfg(not(unix))]
    {
        match (fs::canonicalize(one), fs::canonicalize(other)) {
            (Ok(one), Ok(other)) => one == other,
            _ => false,
        }
    }
}

/// What folders list, each read once: the names as the disk has them, and folded
/// (see [`folded_spelling`]).
#[derive(Default)]
struct Listings(HashMap<PathBuf, (HashSet<std::ffi::OsString>, HashSet<String>)>);

impl Listings {
    /// Whether the folder above `path` lists it under another spelling, and not
    /// under this one. (A folder that cannot be listed lists nothing.)
    fn spell_otherwise(&mut self, path: &Path) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let (names, folded) = self.0.entry(parent.to_path_buf()).or_insert_with(|| {
            let names: HashSet<std::ffi::OsString> = fs::read_dir(parent)
                .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
                .unwrap_or_default();
            let folded = names
                .iter()
                .map(|name| folded_spelling(Path::new(name)))
                .collect();
            (names, folded)
        });
        !names.contains(name) && folded.contains(&folded_spelling(Path::new(name)))
    }
}

/// A folder asked for in part under a spelling the disk does not keep (its letters
/// in another case, a letter in its other form: a folder renamed so while it is
/// watched is asked for under both names), or one the library has songs under in
/// another spelling: its parent is scanned instead, where both spellings are, and
/// the songs under the old one are found again under the new one (as a whole scan
/// finds them). Scanned alone, each spelling's songs would be the other's twins.
fn widen_respelled(
    inner: &Inner,
    root_id: i64,
    root_path: &Path,
    dirs: BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    let fold = folded_spelling;
    // The folders the library has songs in (under this music folder), by their
    // folded spelling.
    let spellings: HashMap<String, HashSet<PathBuf>> = {
        let state = lock(&inner.state);
        let mut spellings: HashMap<String, HashSet<PathBuf>> = HashMap::new();
        let folders: HashSet<&Path> = state
            .tracks
            .values()
            .filter(|entry| entry.track.root_id == Some(root_id))
            .filter_map(|entry| entry.track.path.parent())
            .collect();
        for folder in folders {
            for above in folder.ancestors().take_while(|above| *above != root_path) {
                spellings
                    .entry(fold(above))
                    .or_default()
                    .insert(above.to_path_buf());
            }
        }
        spellings
    };
    let mut listings = Listings::default();
    dirs.into_iter()
        .map(|dir| {
            if dir == root_path {
                return dir;
            }
            // Where the system does not answer with the disk's spelling (see
            // `Spellings`), the listing of the folder above has it. (Asked only of a
            // folder that answers: one that is gone is there under no other spelling,
            // whatever is listed beside where it was.)
            let on_disk = super::resolved(&dir)
                .ok()
                .map(|real| lock(&inner.state).library_path(&real).0);
            let respelled = on_disk.is_some_and(|now| now != dir || listings.spell_otherwise(&dir));
            let known_otherwise = spellings
                .get(&fold(&dir))
                .is_some_and(|known| known.iter().any(|spelled| *spelled != dir));
            match dir.parent() {
                Some(parent) if (respelled || known_otherwise) && parent.starts_with(root_path) => {
                    parent.to_path_buf()
                }
                _ => dir,
            }
        })
        .collect()
}

/// Removes directories that are inside another directory of the set.
fn prune_nested(dirs: BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut kept: HashSet<PathBuf> = HashSet::new();
    // BTreeSet order puts a parent before its children. (Looked up by its ancestors,
    // not compared with every directory kept so far: a tagger that touches a few
    // thousand album folders at once hands in as many.)
    for dir in dirs {
        if !dir.ancestors().any(|above| kept.contains(above)) {
            kept.insert(dir.clone());
            out.push(dir);
        }
    }
    out
}

/// Whether `path` lies in one of `dirs` (or is one of them).
fn lies_in(path: &Path, dirs: &HashSet<&Path>) -> bool {
    path.ancestors().any(|above| dirs.contains(above))
}

fn scan_root(
    inner: &Inner,
    root_id: i64,
    root_path: &Path,
    full: bool,
    dirs: BTreeSet<PathBuf>,
    cancel: &AtomicBool,
) {
    if !root_path.is_dir() {
        inner.set_root_offline(root_id);
        return;
    }
    #[cfg(test)]
    if inner.panic_in_next_scan.swap(false, Ordering::Relaxed) {
        panic!("simulated scan failure");
    }
    inner.set_root_online(root_id);
    inner.adopt_respelled(root_id, root_path, cancel);

    let links = LinkRules::of(inner, root_path);
    let scan_dirs: Vec<PathBuf> = if full {
        vec![root_path.to_path_buf()]
    } else {
        let asked = prune_nested(widen_respelled(
            inner,
            root_id,
            root_path,
            dirs.into_iter()
                .filter(|d| d.starts_with(root_path))
                .collect(),
        ));
        // What a whole scan passes by is not scanned alone either. (A link that was
        // followed once and is not any more, its place being a music folder now, is
        // no longer one to map paths by.)
        let (reached, passed_by): (Vec<PathBuf>, Vec<PathBuf>) = asked
            .into_iter()
            .partition(|dir| links.whole_scan_comes_to(dir));
        if !passed_by.is_empty() {
            lock(&inner.state).links.retain(|link| {
                link.root_id != root_id || !passed_by.iter().any(|dir| link.link.starts_with(dir))
            });
            inner.save_links();
        }
        reached
    };
    if scan_dirs.is_empty() {
        return;
    }
    tracing::debug!(root = %root_path.display(), full, dirs = scan_dirs.len(), "scan started");

    // The songs an earlier version read by other rules, still to be read
    // again (see `TEXT_RULES`).
    let owed: HashSet<TrackId> = lock(&inner.text_owed).clone();
    // Tracks the library already has in the scanned area, including individually
    // registered files that live under this folder (they are adopted by it).
    let scanned: HashSet<&Path> = scan_dirs.iter().map(PathBuf::as_path).collect();
    let known: HashMap<PathBuf, Known> = {
        let state = lock(&inner.state);
        state
            .tracks
            .values()
            .filter(|entry| match entry.track.root_id {
                Some(id) => id == root_id,
                // Files the walk would not visit stay individually registered.
                None => is_walkable(root_path, &entry.track.path),
            })
            // (Every track of the library is looked at here, with the library's
            // state held: by the track's own ancestors, not once for each directory.)
            .filter(|entry| full || lies_in(&entry.track.path, &scanned))
            .map(|entry| {
                let t = &entry.track;
                (
                    t.path.clone(),
                    Known {
                        id: t.id,
                        size: t.file_size,
                        mtime_ns: t.mtime_ns,
                        needs_touch: !t.available || t.root_id != Some(root_id),
                        reread: reads_again(t, &owed),
                        art_id: t.art_id.clone(),
                        folder_art: entry.folder_art,
                    },
                )
            })
            .collect()
    };

    let readers = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .clamp(1, MAX_TAG_READERS);
    let (work_tx, work_rx) = sync_channel::<Work>(CHANNEL_CAPACITY);
    let (out_tx, out_rx) = sync_channel::<Outcome>(CHANNEL_CAPACITY);
    let work_rx = Mutex::new(work_rx);
    let folder_art: FolderArt = Mutex::new(HashMap::new());
    let mut came = Came::default();
    // Whether everything the scan read is in the library (see `commit_batch`).
    let mut all_stored = true;
    // Every track with a higher id than this was added by this scan.
    let newest_before = lock(&inner.state).tracks.keys().copied().max().unwrap_or(0);
    // A whole scan also reads again what changed on the disk since the last one
    // began without a new time of its own (see `changed_since`).
    let changed_after = full
        .then(|| {
            lock(&inner.state)
                .root(root_id)
                .and_then(|root| root.last_scan_at)
        })
        .flatten();
    // When this one begins: what it is recorded as of (see `finish_scan`).
    let began = unix_now();

    let walk = std::thread::scope(|scope| {
        let walker = {
            let out_tx = out_tx.clone();
            let known = &known;
            let scan_dirs = &scan_dirs;
            let links = &links;
            std::thread::Builder::new()
                .name("oneum-walk".into())
                .spawn_scoped(scope, move || {
                    walk(
                        inner,
                        links,
                        scan_dirs,
                        known,
                        changed_after,
                        &work_tx,
                        &out_tx,
                        cancel,
                    )
                })
        };
        for n in 0..readers {
            let out_tx = out_tx.clone();
            let work_rx = &work_rx;
            let folder_art = &folder_art;
            let spawned = std::thread::Builder::new()
                .name(format!("oneum-tags-{n}"))
                .spawn_scoped(scope, move || {
                    read_worker(inner, work_rx, &out_tx, folder_art, cancel)
                });
            if let Err(err) = spawned {
                tracing::warn!(%err, "could not start a tag reader thread");
            }
        }
        drop(out_tx);

        // This thread is the single database writer. Should it fail (a panic while a
        // batch is written or shown), the walker and the readers must still come to
        // an end: the scope waits for them before the failure is passed on, and they
        // wait for this thread to take what they have found. They are told to stop,
        // and what they still hand in is taken and dropped until all of them are gone.
        struct WriterGone<'a> {
            cancel: &'a AtomicBool,
            outcomes: &'a Receiver<Outcome>,
        }
        impl Drop for WriterGone<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.cancel.store(true, Ordering::Relaxed);
                    while self.outcomes.recv().is_ok() {}
                }
            }
        }
        let _writer_gone = WriterGone {
            cancel,
            outcomes: &out_rx,
        };
        let mut batch: Vec<Outcome> = Vec::with_capacity(BATCH_ROWS);
        let mut last_publish = Instant::now();
        let mut owed_saved = Instant::now();
        loop {
            let received = out_rx.recv_timeout(BATCH_MAX_WAIT);
            let disconnected = matches!(received, Err(RecvTimeoutError::Disconnected));
            let timed_out = matches!(received, Err(RecvTimeoutError::Timeout));
            if let Ok(outcome) = received {
                batch.push(outcome);
            }
            if batch.len() >= BATCH_ROWS || ((timed_out || disconnected) && !batch.is_empty()) {
                commit_batch(
                    inner,
                    root_id,
                    std::mem::take(&mut batch),
                    cancel,
                    &mut came,
                    &mut all_stored,
                );
                let interval =
                    Duration::from_millis(inner.publish_interval_ms.load(Ordering::Relaxed));
                // (After an update every song may be on the list. An app that is ended
                // before the scan is through, as a phone does with one that is out of
                // sight, goes on from here and does not read them all again.)
                if owed_saved.elapsed() >= interval * OWED_SAVE_EVERY {
                    inner.save_text_owed();
                    owed_saved = Instant::now();
                }
                if last_publish.elapsed() >= interval {
                    inner.publish();
                    last_publish = Instant::now();
                } else {
                    inner.notify();
                }
            }
            if disconnected {
                break;
            }
        }

        match walker {
            Ok(handle) => handle.join().unwrap_or_default(),
            Err(err) => {
                tracing::warn!(%err, "could not start the directory walker thread");
                WalkResult::default()
            }
        }
    });

    if walk.finished && !cancel.load(Ordering::Relaxed) {
        remember_links(inner, root_id, root_path, full, &scan_dirs, &walk);
        if walk.complete() {
            let shown = finish_scan(
                inner,
                root_id,
                root_path,
                full,
                &known,
                &walk,
                &came,
                newest_before,
                all_stored,
                began,
                cancel,
            );
            if full && shown {
                inner.forget_removed_that_are_gone(root_path);
            }
        } else {
            // Part of the folder could not be read. New and changed files have been
            // taken in, but nothing is concluded from what was not seen: no track is
            // removed, marked missing or relinked, and the scan is not recorded.
            tracing::info!(
                unreadable = walk.unreadable,
                "scan incomplete: some directories could not be read; nothing was removed"
            );
        }
        if !walk.closed.is_empty() {
            // (Not worth a line of the log each time: on a phone the folders are
            // looked through every half minute.)
            tracing::debug!(
                closed = walk.closed.len(),
                "directories the scan is not let into were passed by"
            );
        }
    }
    inner.reload_playlists();
    inner.publish();
    // (An album that some songs left and others are still on is none that went.)
    lock(&inner.state).moved_albums.clear();
    inner.save_sheet_records();
    inner.save_text_owed();
}

/// Records the directory links the walk followed, replacing what was known about the
/// scanned area (a scanned directory that is itself a link included: the walk gives
/// it again if it still is one), and keeps the record for the next run.
///
/// A link the walk did not give again is forgotten: it is no link any more, leads
/// elsewhere, or is not followed any more. Unless the walk could not have given it
/// though it is the link that was followed:
/// - it leads nowhere just now, its drive being away (or lies behind such a link).
///   The songs behind it are kept as unavailable, and it is a followed link like them:
///   a file opened where it led, once the drive is back, is the song under the link,
///   and the watcher asks about it to see the drive come back (`watch`);
/// - the walk did not see the place it lies in (it was not let in, or could not read
///   part of the folder), and what is there is still that link.
fn remember_links(
    inner: &Inner,
    root_id: i64,
    root_path: &Path,
    full: bool,
    scan_dirs: &[PathBuf],
    walk: &WalkResult,
) {
    let in_area = |link: &FollowedLink| {
        link.root_id == root_id && (full || scan_dirs.iter().any(|dir| link.link.starts_with(dir)))
    };
    let given: HashSet<&Path> = walk.links.iter().map(|(link, ..)| link.as_path()).collect();
    // (The disk is asked with the library's state let go.)
    let not_given: Vec<FollowedLink> = lock(&inner.state)
        .links
        .iter()
        .filter(|link| in_area(link) && !given.contains(link.link.as_path()))
        .cloned()
        .collect();
    let kept: Vec<FollowedLink> = not_given
        .into_iter()
        .filter(|link| {
            let away = link.leads_nowhere_now()
                || (fs::symlink_metadata(&link.link).is_err()
                    && behind_broken_symlink(&link.link, root_path));
            let not_seen = walk.unreadable > 0 || walk.is_closed(&link.link);
            away || (not_seen && link.is_still_that_link())
        })
        .collect();
    {
        let mut state = lock(&inner.state);
        state.links.retain(|link| !in_area(link));
        // (Not for a folder that left the library meanwhile.)
        if state.root(root_id).is_some() {
            state.links.extend(kept);
            for (link, target, text) in &walk.links {
                state.links.push(FollowedLink {
                    root_id,
                    link: link.clone(),
                    target: target.clone(),
                    text: text.clone(),
                });
            }
        }
    }
    inner.save_links();
}

#[allow(clippy::too_many_arguments)]
fn walk(
    inner: &Inner,
    links: &LinkRules,
    dirs: &[PathBuf],
    known: &HashMap<PathBuf, Known>,
    changed_after: Option<i64>,
    work_tx: &SyncSender<Work>,
    out_tx: &SyncSender<Outcome>,
    cancel: &AtomicBool,
) -> WalkResult {
    let counters = &inner.counters;
    let mut result = WalkResult::default();
    // Directories that count as ones that cannot be read (tests only, see
    // `Library::debug_fail_reading`), and how many of them this walk came to.
    let failing: HashSet<PathBuf> = lock(&inner.fail_reading).clone();
    let failed = std::cell::Cell::new(0usize);
    for dir in dirs {
        match fs::symlink_metadata(dir) {
            Ok(_) => {}
            // The directory is gone: whatever was known below it is missing.
            Err(err) if is_absent(&err) => continue,
            Err(err) if is_denied(&err) => {
                result.closed.push(dir.clone());
                continue;
            }
            Err(_) => {
                result.unreadable += 1;
                continue;
            }
        }
        if failing.contains(dir) {
            result.unreadable += 1;
            continue;
        }
        // The directory being listed at each depth of the walk, and those whose
        // entries were asked for one by one (see `closed_entries_of`).
        let mut trail: Vec<PathBuf> = Vec::new();
        let mut asked: HashSet<PathBuf> = HashSet::new();
        // Where the walk starts: a link below that leads there or above it leads in a
        // circle that the walk, starting here, cannot see as one.
        let start = super::resolved(dir).unwrap_or_else(|_| dir.to_path_buf());
        // In each folder its CUE sheets come first: the files they cover are then known
        // when the walk comes to them.
        let entries = WalkDir::new(dir)
            .follow_links(true)
            .sort_by(|a, b| {
                let rank = |entry: &walkdir::DirEntry| !is_sheet(entry.path());
                rank(a)
                    .cmp(&rank(b))
                    .then_with(|| a.file_name().cmp(b.file_name()))
            })
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if is_hidden(entry.file_name()) {
                    return false;
                }
                if !failing.is_empty() && failing.contains(entry.path()) {
                    failed.set(failed.get() + 1);
                    return false;
                }
                // (Asked only where there are such folders: elsewhere it would cost a
                // look at every entry for nothing.)
                if cfg!(windows) && entry.metadata().is_ok_and(|meta| is_system_folder(&meta)) {
                    return false;
                }
                // A link out of the folder is followed, but not just anywhere.
                let target = (entry.path_is_symlink() && entry.file_type().is_dir())
                    .then(|| super::resolved(entry.path()).ok())
                    .flatten();
                target.is_none_or(|target| !start.starts_with(&target) && links.follows(&target))
            });
        for entry in entries {
            if cancel.load(Ordering::Relaxed) {
                return result;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    // Gone since its folder was listed, or a link that leads nowhere
                    // (to nothing, or through a file): there is nothing there to see.
                    let vanished = err.io_error().is_some_and(is_absent);
                    // A link that points (directly or in a circle) at itself resolves to
                    // nothing, just like a dangling one.
                    let link_loop = err.loop_ancestor().is_some()
                        || err
                            .io_error()
                            .is_some_and(|io| io.raw_os_error() == Some(ELOOP));
                    if link_loop {
                        tracing::debug!("symbolic link loop skipped");
                    } else if !vanished {
                        note_unseen(&err, dir, &trail, &mut asked, &mut result);
                    }
                    continue;
                }
            };
            let path = entry.path();
            if entry.file_type().is_dir() {
                trail.truncate(entry.depth());
                trail.push(path.to_path_buf());
                // A link that was followed (also one the scan started at: a scan of
                // it alone would otherwise forget it, see `remember_links`). The music
                // folder itself may be a link too, which is the folder's own path.
                if (entry.depth() > 0 || *dir != links.root)
                    && entry.path_is_symlink()
                    && let Ok(target) = super::resolved(path)
                {
                    // (With what the link says: by that it is known again as this
                    // link, see `FollowedLink`.)
                    let text = fs::read_link(path).unwrap_or_default();
                    result.links.push((path.to_path_buf(), target, text));
                }
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            if is_sheet(path) {
                if !walk_sheet(inner, path, known, &mut result, work_tx, out_tx) {
                    return result;
                }
                continue;
            }
            if !tags::has_audio_extension(path) {
                if let Some(priority) = art::cover_priority(path)
                    && let Some(dir) = path.parent()
                    && result
                        .covers
                        .get(dir)
                        .is_none_or(|(best, _)| priority < *best)
                {
                    result
                        .covers
                        .insert(dir.to_path_buf(), (priority, path.to_path_buf()));
                }
                continue;
            }
            // Taken in as the tracks of its sheet.
            if result.covered.contains_key(path) {
                continue;
            }
            let known_file = known.get(path);
            if known_file.is_some() {
                result.encountered.insert(path.to_path_buf());
            } else if inner.is_removed(path) {
                // Removed from the library by the user: it is not taken in again.
                result.met_removed(path);
                continue;
            }
            counters.files_found.fetch_add(1, Ordering::Relaxed);
            let Ok(meta) = entry.metadata() else {
                counters.errors.fetch_add(1, Ordering::Relaxed);
                counters.files_done.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let (size, mtime) = (meta.len(), mtime_ns(&meta));
            if known_file.is_none()
                && let Some(dir) = path.parent()
            {
                let key = folder_and_size(dir, size);
                // The file of a sheet that cannot be read just now: it is its tracks.
                if result.held.contains(&key) {
                    counters.files_done.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                result.new_sizes.insert(key);
            }
            if let Some(known_file) = known_file
                && known_file.size == size
                && known_file.mtime_ns == mtime
                && !known_file.reread
                && !changed_since(inner, path, &meta, changed_after)
            {
                counters.files_done.fetch_add(1, Ordering::Relaxed);
                if known_file.needs_touch && out_tx.send(Outcome::Touch(known_file.id)).is_err() {
                    return result;
                }
                continue;
            }
            // A file that was already found unusable and has not changed since.
            if let Some(skipped) = found_unusable(inner, path, size, mtime) {
                let counter = if skipped.unsupported {
                    &counters.unsupported
                } else {
                    &counters.errors
                };
                counter.fetch_add(1, Ordering::Relaxed);
                counters.files_done.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if known_file.is_some() {
                result.reread.insert(path.to_path_buf());
            }
            let work = Work {
                path: path.to_path_buf(),
                size,
                mtime_ns: mtime,
                sheet: None,
            };
            if work_tx.send(work).is_err() {
                return result;
            }
        }
        result.unreadable += failed.take();
    }
    result.finished = true;
    result
}

fn read_worker(
    inner: &Inner,
    work_rx: &Mutex<Receiver<Work>>,
    out_tx: &SyncSender<Outcome>,
    folder_art: &FolderArt,
    cancel: &AtomicBool,
) {
    loop {
        // The guard is dropped before the file is read, so readers work in parallel.
        let next = lock(work_rx).recv();
        let Ok(work) = next else { break };
        if cancel.load(Ordering::Relaxed) {
            continue; // drain so the walker is never blocked on a full channel
        }
        if let Some(sheet) = &work.sheet {
            let read = read_sheet(
                inner,
                &work.path,
                &sheet.audio,
                work.size,
                work.mtime_ns,
                folder_art,
            );
            inner.counters.files_done.fetch_add(1, Ordering::Relaxed);
            match read {
                Ok(tracks) => {
                    let states: Vec<(PathBuf, i64)> = tracks
                        .iter()
                        .map(|t| (t.path.clone(), t.mtime_ns))
                        .collect();
                    for track in tracks {
                        if out_tx.send(Outcome::Read(Box::new(track))).is_err() {
                            return;
                        }
                    }
                    let taken = states
                        .iter()
                        .filter_map(|(path, _)| super::cue::track_number(path))
                        .collect();
                    let done = Outcome::SheetRead {
                        key: sheet_key(&work.path),
                        record: super::SheetRecord::new(
                            sheet.stamp,
                            Stamp {
                                mtime_ns: work.mtime_ns,
                                size: work.size,
                            },
                            taken,
                        ),
                        tracks: states,
                    };
                    if out_tx.send(done).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    tracing::debug!(%err, "CUE sheet skipped");
                    inner.counters.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            continue;
        }
        let result = read_file(inner, &work.path, work.size, work.mtime_ns, folder_art);
        inner.counters.files_done.fetch_add(1, Ordering::Relaxed);
        match result {
            Ok(file) => {
                if out_tx.send(Outcome::Read(Box::new(file))).is_err() {
                    break;
                }
            }
            Err(ReadError::Unsupported(_)) => {
                inner.counters.unsupported.fetch_add(1, Ordering::Relaxed);
            }
            Err(ReadError::Failed(_)) => {
                inner.counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// A sheet that was read: its key, what to record of it, and the path and state of
/// each file read from it.
pub(crate) type SheetRead = (String, super::SheetRecord, Vec<(PathBuf, i64)>);

/// Records sheets as read. A sheet counts as read once all the files read from it are
/// in the library as they were read (they may have come in an earlier batch; a failed
/// commit leaves the sheet to be read again).
pub(crate) fn record_sheets_read(inner: &Inner, sheets: Vec<SheetRead>) {
    if sheets.is_empty() {
        return;
    }
    let done: Vec<(String, super::SheetRecord)> = {
        let state = lock(&inner.state);
        sheets
            .into_iter()
            .filter(|(_, _, tracks)| {
                tracks.iter().all(|(path, stamp)| {
                    // (A track the user removed is as good as in: it was read, and is
                    // kept out on purpose.)
                    inner.is_removed(path)
                        || state
                            .id_of_path(path)
                            .and_then(|id| state.tracks.get(&id))
                            .is_some_and(|entry| entry.track.mtime_ns == *stamp)
                })
            })
            .map(|(key, record, _)| (key, record))
            .collect()
    };
    if !done.is_empty() {
        lock(&inner.sheets_read).extend(done);
        inner.sheets_dirty.store(true, Ordering::Release);
    }
}

/// Writes a batch of what the readers found. `all_stored` is cleared when the batch
/// could not be written: the scan has then read files that are not in the library as
/// they were read, and is not one to record (see `finish_scan`).
fn commit_batch(
    inner: &Inner,
    root_id: i64,
    batch: Vec<Outcome>,
    cancel: &AtomicBool,
    came: &mut Came,
    all_stored: &mut bool,
) {
    let mut files = Vec::with_capacity(batch.len());
    let mut touches = Vec::new();
    let mut sheets = Vec::new();
    for outcome in batch {
        match outcome {
            Outcome::Read(file) => {
                let mut file = *file;
                file.root_id = Some(root_id);
                files.push(file);
            }
            Outcome::Touch(id) => touches.push(id),
            Outcome::SheetRead {
                key,
                record,
                tracks,
            } => sheets.push((key, record, tracks)),
        }
    }
    let replaced: HashSet<TrackId> = replaced_by(inner, &files).into_iter().collect();
    let committed = inner
        .try_commit_scanned(files, &touches, Some(root_id), Some(cancel))
        .unwrap_or_else(|super::NotStored| {
            *all_stored = false;
            Vec::new()
        });
    record_sheets_read(inner, sheets);
    let mut added = 0;
    let mut updated = 0;
    for (id, is_new) in committed {
        if is_new {
            added += 1;
            came.new.push(id);
        } else {
            updated += 1;
            if replaced.contains(&id) {
                came.replaced.push(id);
            }
        }
    }
    if added > 0 {
        let now = Instant::now();
        let mut recent = lock(&inner.recently_added);
        while recent.len() + added as usize > RELINK_MEMORY
            || recent
                .front()
                .is_some_and(|(_, at)| now.duration_since(*at) > RELINK_WINDOW)
        {
            if recent.pop_front().is_none() {
                break;
            }
        }
        let fresh = &came.new[came.new.len().saturating_sub(added as usize)..];
        recent.extend(fresh.iter().map(|id| (*id, now)));
    }
    let counters = &inner.counters;
    counters.tracks_added.fetch_add(added, Ordering::Relaxed);
    counters
        .tracks_updated
        .fetch_add(updated, Ordering::Relaxed);
}

/// What identifies "the same recording" when a file has moved: size, duration and tags.
/// A title that merely repeats the file name (untagged file) is ignored, since it
/// changes with a rename.
#[derive(PartialEq, Eq, Hash)]
struct RelinkKey {
    size: u64,
    duration_ms: u64,
    title: Option<String>,
    artist: String,
    album: String,
}

fn relink_key(track: &Track) -> RelinkKey {
    let stem = track.path.file_stem().map(|s| s.to_string_lossy());
    let untitled = stem.is_some_and(|stem| stem == track.title.as_str());
    RelinkKey {
        size: track.file_size,
        duration_ms: track.duration_ms,
        title: (!untitled).then(|| track.title.clone()),
        artist: track.artist.clone(),
        album: track.album.clone(),
    }
}

/// Pairs missing tracks with newly found files. A pair is made only when it is
/// unambiguous: one missing track and one new file share a key, or — among several —
/// exactly one of each has the same file name. Several missing tracks and one new file
/// are no such doubt where the file says what it is (a title): they were copies of one
/// song, and what was done with any of them belongs to the one that is there. All are
/// paired with it then, the one that had its file name first.
pub(super) fn match_relinks(missing: &[Arc<Track>], new: &[Arc<Track>]) -> Vec<(TrackId, TrackId)> {
    // Per key: (missing tracks, new files).
    type Group<'a> = (Vec<&'a Arc<Track>>, Vec<&'a Arc<Track>>);
    let mut groups: HashMap<RelinkKey, Group<'_>> = HashMap::new();
    for track in missing {
        groups.entry(relink_key(track)).or_default().0.push(track);
    }
    for track in new {
        if let Some(group) = groups.get_mut(&relink_key(track)) {
            group.1.push(track);
        }
    }
    let mut pairs = Vec::new();
    for (key, (gone, found)) in groups {
        if found.is_empty() {
            continue;
        }
        if gone.len() == 1 && found.len() == 1 {
            pairs.push((gone[0].id, found[0].id));
            continue;
        }
        if let [found] = found[..]
            && key.title.is_some()
        {
            let mut copies = gone;
            let name = found.path.file_name();
            copies.sort_by_key(|t| (t.path.file_name() != name, t.id));
            pairs.extend(copies.iter().map(|copy| (copy.id, found.id)));
            continue;
        }
        for old in &gone {
            let name = old.path.file_name();
            let same_name_new: Vec<_> = found
                .iter()
                .filter(|t| t.path.file_name() == name)
                .collect();
            let same_name_old = gone.iter().filter(|t| t.path.file_name() == name).count();
            if same_name_new.len() == 1 && same_name_old == 1 {
                pairs.push((old.id, same_name_new[0].id));
            }
        }
    }
    pairs
}

/// Like [`match_relinks`], without the pairs that `refuse` turns down: above all those
/// whose sounds are known to differ ([`SoundCheck::differ`]), since a file of the same
/// size, length and tags that holds other audio is another song, and must not get the
/// stars and plays of the one that went. (`refuse` is asked once the pairing is done,
/// pair by pair, so a pair it turns down leaves the others as they were.)
///
/// Nothing is paired by its sound alone (a file a tagger gave new tags and moved in
/// one go, another size with other tags): a print is of the start of a file's audio
/// only, and another song can begin as the one that went did. Such a file is offered
/// in the window for missing songs (`Library::relink_candidates`), where the listener
/// can hear it.
pub(super) fn match_relinks_unless(
    missing: &[Arc<Track>],
    new: &[Arc<Track>],
    refuse: impl Fn(&Track, &Track) -> bool,
) -> Vec<(TrackId, TrackId)> {
    let pairs = match_relinks(missing, new);
    if pairs.is_empty() {
        return pairs;
    }
    let gone: HashMap<TrackId, &Track> = missing.iter().map(|t| (t.id, t.as_ref())).collect();
    let found: HashMap<TrackId, &Track> = new.iter().map(|t| (t.id, t.as_ref())).collect();
    pairs
        .into_iter()
        .filter(|(old, new)| match (gone.get(old), found.get(new)) {
            (Some(old), Some(new)) => !refuse(old, new),
            _ => false,
        })
        .collect()
}

/// Tells two files apart by their sound where their size, length and tags do not:
/// whether the file that is there holds other audio than the one that went did.
///
/// The print of the one that went is the one kept of it, or one made now where its
/// file is still there as the library knows it (a folder that leaves the library);
/// without one nothing is known. A print kept of the file that is there is compared
/// first, which reads no file. Without one, a file of the same name, size and
/// modification time is taken for the very one (a folder that was renamed has its
/// files read for nothing else); any other is read for its print. Where that cannot
/// be done for `cancel`, the two are taken to differ: nothing is handed over on a
/// guess.
///
/// The prints it makes are kept for the files ([`SoundCheck::keep_made`]), so that
/// they are not made again.
pub(super) struct SoundCheck<'a> {
    inner: &'a Inner,
    cancel: &'a AtomicBool,
    /// The prints made here, of which file.
    made: std::cell::RefCell<HashMap<TrackId, MadePrint>>,
}

/// A print made of a file as it was then: its modification time, its size, and the
/// print.
type MadePrint = (i64, u64, [u8; 16]);

impl<'a> SoundCheck<'a> {
    pub(super) fn new(inner: &'a Inner, cancel: &'a AtomicBool) -> Self {
        Self {
            inner,
            cancel,
            made: std::cell::RefCell::new(HashMap::new()),
        }
    }

    /// Whether `there` is known to hold other audio than `gone` held, or cannot be
    /// told from it for `cancel`.
    pub(super) fn differ(&self, gone: &Track, there: &Track) -> bool {
        let Some(print) = self.print_of_gone(gone) else {
            return false;
        };
        if let Some(its) = self.kept(there) {
            return its != print;
        }
        if there.mtime_ns == gone.mtime_ns
            && there.file_size == gone.file_size
            && there.path.file_name() == gone.path.file_name()
        {
            return false;
        }
        match self.make(there) {
            Some(its) => its != print,
            None => self.cancel.load(Ordering::Relaxed),
        }
    }

    /// The print of the file that is there: the one kept or made of it, or one made
    /// now (none once `cancel` is set, or of a file no print can be made of).
    pub(super) fn print(&self, there: &Track) -> Option<[u8; 16]> {
        self.kept(there).or_else(|| self.make(there))
    }

    /// The print kept of `track`'s file as it is in the library, or made here.
    fn kept(&self, track: &Track) -> Option<[u8; 16]> {
        if let Some((_, _, print)) = self.made.borrow().get(&track.id) {
            return Some(*print);
        }
        lock(&self.inner.db).print_of(track.id).ok().flatten()
    }

    /// A print made now of `track`'s file (none once `cancel` is set).
    fn make(&self, track: &Track) -> Option<[u8; 16]> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let made = crate::audio::decoder::sound_print(&track.path)?;
        self.made
            .borrow_mut()
            .insert(track.id, (track.mtime_ns, track.file_size, made));
        Some(made)
    }

    /// The print of the file that went: the one kept of it, or, where the file is
    /// still there as the library knows it (the same size and modification time), one
    /// made now.
    fn print_of_gone(&self, gone: &Track) -> Option<[u8; 16]> {
        if let Some(kept) = self.kept(gone) {
            return Some(kept);
        }
        let meta = fs::metadata(&gone.path).ok()?;
        let as_known =
            meta.is_file() && meta.len() == gone.file_size && mtime_ns(&meta) == gone.mtime_ns;
        if as_known { self.make(gone) } else { None }
    }

    /// Keeps the prints made here: for the files they were made of, and for a row
    /// that took one of those files over (`moved`: the row that stays, and the one
    /// whose file it took).
    pub(super) fn keep_made(&self, moved: &[(TrackId, TrackId)]) {
        let made = self.made.borrow();
        if made.is_empty() {
            return;
        }
        let mut rows: Vec<(TrackId, i64, u64, Option<[u8; 16]>)> = made
            .iter()
            .map(|(id, (mtime_ns, size, print))| (*id, *mtime_ns, *size, Some(*print)))
            .collect();
        rows.extend(moved.iter().filter_map(|(keep, took)| {
            made.get(took)
                .map(|(mtime_ns, size, print)| (*keep, *mtime_ns, *size, Some(*print)))
        }));
        if let Err(err) = lock(&self.inner.db).set_prints(&rows) {
            tracing::warn!(%err, "could not keep the prints made while relinking");
        }
    }
}

/// Of the songs that went (`gone`, all that this scan found gone), those whose sound
/// a file in the library holds: one of their shape (see [`SoundKey`]) whose print is
/// the print made of the file that went, not one of `gone` itself, and there (or away
/// with its folder). That is not enough to hand a song over (a print is of the start
/// of the audio only), but it is enough
///
/// - to let such a song go as one whose file is gone, where that file came in this
///   scan (`new_ids`) and the folder is not known otherwise (`in_scan`): its files were
///   given new tags and names, by a tagger say; the songs that are not found so stay
///   in doubt, as the folder may be another drive;
/// - to keep a song that was played, with nothing else done with it (no heart, no
///   stars), for the listener to link by hand to that file (`to_keep`): its plays
///   would go with it otherwise. It is kept for as long as such a file is there, as
///   every scan of its folder asks again (reading a file whose print is not kept for
///   the state it is in).
#[derive(Default)]
struct SoundsHeld {
    in_scan: HashSet<TrackId>,
    to_keep: HashSet<TrackId>,
}

fn sounds_held(
    inner: &Inner,
    gone: &[TrackId],
    new_ids: &[TrackId],
    cancel: &AtomicBool,
) -> SoundsHeld {
    let mut held = SoundsHeld::default();
    let leaving: HashSet<TrackId> = gone.iter().copied().collect();
    let came: HashSet<TrackId> = new_ids.iter().copied().collect();
    // The songs that went, with a shape; and the files of the library of those shapes.
    let (went, by_shape) = {
        let state = lock(&inner.state);
        let went: Vec<Arc<Track>> = gone
            .iter()
            .filter_map(|id| state.tracks.get(id).map(|entry| Arc::clone(&entry.track)))
            .filter(|t| sound_key(t).is_some())
            .collect();
        if went.is_empty() {
            return held;
        }
        let shapes: HashSet<SoundKey> = went.iter().filter_map(|t| sound_key(t)).collect();
        let away: HashSet<i64> = state
            .roots
            .iter()
            .filter(|root| !root.online)
            .map(|root| root.id)
            .collect();
        let mut by_shape: HashMap<SoundKey, Vec<Arc<Track>>> = HashMap::new();
        for track in state.tracks.values().map(|entry| &entry.track) {
            let there = track.available || track.root_id.is_some_and(|root| away.contains(&root));
            if !there || leaving.contains(&track.id) || super::Library::is_remote(track.id) {
                continue;
            }
            if let Some(key) = sound_key(track).filter(|key| shapes.contains(key)) {
                by_shape.entry(key).or_default().push(Arc::clone(track));
            }
        }
        (went, by_shape)
    };
    let sounds = SoundCheck::new(inner, cancel);
    for chunk in went.chunks(SMALL_CHUNK) {
        let prints: Vec<(&Arc<Track>, [u8; 16])> = {
            let db = lock(&inner.db);
            chunk
                .iter()
                .filter_map(|t| db.print_of(t.id).ok().flatten().map(|print| (t, print)))
                .collect()
        };
        for (track, print) in prints {
            let Some(alike) = sound_key(track).and_then(|key| by_shape.get(&key)) else {
                continue;
            };
            // (A song with a heart or stars is kept anyway: only the files of this
            // scan are looked at for it.)
            let worth_keeping = track.play_count > 0 && !track.favorite && track.rating == 0;
            let holds = |there: &Arc<Track>| {
                let its = if there.available {
                    sounds.print(there)
                } else {
                    sounds.kept(there)
                };
                its == Some(print)
                    && (!there.available || came.contains(&there.id) || !file_is_gone(&there.path))
            };
            if alike.iter().filter(|t| came.contains(&t.id)).any(holds) {
                held.in_scan.insert(track.id);
                if worth_keeping {
                    held.to_keep.insert(track.id);
                }
            } else if worth_keeping && alike.iter().filter(|t| !came.contains(&t.id)).any(holds) {
                held.to_keep.insert(track.id);
            }
        }
    }
    sounds.keep_made(&[]);
    held
}

/// Shorter than this, a song's sound says too little of it: no file is offered for a
/// missing song by its shape alone (see [`same_shape`]), nor taken as a sign of the
/// song that went (see [`sounds_held`]).
const SOUND_ALONE_FROM_MS: u64 = 10_000;

/// The shape of a file's sound, whatever its tags say: what new tags leave as it
/// was. Two songs can have one shape; whether they are one recording is told by
/// their prints (`audio::decoder::sound_print`).
#[derive(PartialEq, Eq, Hash)]
struct SoundKey {
    duration_ms: u64,
    codec: String,
    sample_rate: u32,
    channels: u8,
    bit_depth: Option<u8>,
}

/// Whether two files are of one shape (see [`SoundKey`]; none is of a shape with a
/// file too short to be told by it).
pub(super) fn same_shape(a: &Track, b: &Track) -> bool {
    sound_key(a).is_some_and(|key| Some(key) == sound_key(b))
}

fn sound_key(track: &Track) -> Option<SoundKey> {
    (track.duration_ms >= SOUND_ALONE_FROM_MS).then(|| SoundKey {
        duration_ms: track.duration_ms,
        codec: track.codec.clone(),
        sample_rate: track.sample_rate,
        channels: track.channels,
        bit_depth: track.bit_depth,
    })
}

/// True if the nearest existing ancestor of `path` (or `path` itself) is a symbolic link
/// whose target is gone — e.g. a link into an unplugged drive. Such files are treated
/// like an offline folder rather than as deleted.
pub(super) fn behind_broken_symlink(path: &Path, root: &Path) -> bool {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if let Ok(meta) = fs::symlink_metadata(candidate) {
            return meta.file_type().is_symlink() && fs::metadata(candidate).is_err();
        }
        if candidate == root {
            break;
        }
        current = candidate.parent();
    }
    false
}

/// Updates the artwork of unchanged tracks when the cover image in their folder was
/// added, replaced or removed. (Changed files get theirs when they are read.)
fn refresh_folder_art(
    inner: &Inner,
    known: &HashMap<PathBuf, Known>,
    walk: &WalkResult,
    cancel: &AtomicBool,
) {
    let mut by_dir: HashMap<&Path, Vec<&Known>> = HashMap::new();
    for (path, known) in known {
        if walk.encountered.contains(path)
            && !walk.reread.contains(path)
            && let Some(dir) = super::cue::backing_file(path).parent()
        {
            by_dir.entry(dir).or_default().push(known);
        }
    }
    let mut changes: Vec<(TrackId, Option<String>, bool)> = Vec::new();
    for (dir, tracks) in by_dir {
        let cover = walk.covers.get(dir).map(|(_, path)| path);
        if cover.is_none() && tracks.iter().all(|t| !t.folder_art) {
            continue; // no cover here and nobody is using one
        }
        // The id the current cover would have (cheap), and — only if some track needs
        // it — the id after actually caching it (`None` if it cannot be decoded).
        let current = cover.and_then(|path| art::ArtCache::folder_image_id(path));
        let mut cached: Option<Option<String>> = None;
        let mut usable = || {
            cached
                .get_or_insert_with(|| cover.and_then(|path| inner.art.store_folder_image(path)))
                .clone()
        };
        for track in tracks {
            if track.folder_art {
                if track.art_id != current {
                    let art_id = usable();
                    if art_id != track.art_id {
                        changes.push((track.id, art_id.clone(), art_id.is_some()));
                    }
                }
            } else if track.art_id.is_none() {
                if current.is_some()
                    && let Some(art_id) = usable()
                {
                    changes.push((track.id, Some(art_id), true));
                }
            } else if current.is_some() && track.art_id == current {
                // A row written before the source of the artwork was recorded.
                changes.push((track.id, current.clone(), true));
            }
        }
    }
    for chunk in changes.chunks(BATCH_ROWS) {
        let mut db = lock(&inner.db);
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        match db.set_tracks_art(chunk) {
            Ok(()) => {
                let mut state = lock(&inner.state);
                for (id, art_id, folder_art) in chunk {
                    state.set_art(*id, art_id.clone(), *folder_art);
                }
            }
            Err(err) => tracing::warn!(%err, "could not update folder artwork"),
        }
    }
}

/// The tracks of the files that a scan read and took in, for finding again the songs
/// that went ([`relink_moved`]).
#[derive(Default)]
struct Came {
    /// Those of files the library did not know.
    new: Vec<TrackId>,
    /// Those of files it knew, and that are other files now (of another size or
    /// time): one that went may have been moved over them.
    replaced: Vec<TrackId>,
}

/// The tracks of the files among `files` that the library knows as they are no longer
/// (see [`Came::replaced`]). Asked before the files are written to it.
fn replaced_by(inner: &Inner, files: &[ScannedFile]) -> Vec<TrackId> {
    let state = lock(&inner.state);
    files
        .iter()
        .filter_map(|file| {
            let id = state.id_of_path(&file.path)?;
            let was = &state.tracks.get(&id)?.track;
            (was.file_size != file.size || was.mtime_ns != file.mtime_ns).then_some(id)
        })
        .collect()
}

/// What [`relink_moved`] reconnected.
#[derive(Default)]
struct Relinked {
    /// Every track that has its file again: as its own row, or handed over to the row
    /// of a file the library had already.
    done: HashSet<TrackId>,
    /// Of the scan's own missing tracks, those whose file the scan itself found (in
    /// the folder it scans, that is). Only these show that the folder is the one that
    /// was scanned before: a file that came into another music folder, or one that has
    /// been there for long, is as much there while this folder's drive is away.
    found_here: Vec<TrackId>,
}

/// Reconnects tracks whose files are gone with files that have just been found.
///
/// "Gone" are this scan's missing tracks and every track in the library that is
/// currently unavailable; "found" are the tracks this scan added and those other scans
/// added in the last couple of minutes. That covers a file moved to another music folder
/// (whichever folder is scanned first) and a move the watcher reported in two parts.
/// A file moved over one that the library knew is there under that one's row: see
/// [`Came::replaced`].
fn relink_moved(inner: &Inner, missing: &[TrackId], came: &Came, cancel: &AtomicBool) -> Relinked {
    let mut relinked = Relinked::default();
    if missing.is_empty()
        && came.new.is_empty()
        && came.replaced.is_empty()
        && lock(&inner.recently_added).is_empty()
    {
        return relinked; // nothing was found that a missing track could have moved to
    }
    let (gone, found, older, replaced, away) = {
        let state = lock(&inner.state);
        let listed: HashSet<TrackId> = missing.iter().chain(&came.new).copied().collect();
        let track = |id: &TrackId| state.tracks.get(id).map(super::Entry::as_file);
        let mut gone: Vec<Arc<Track>> = missing.iter().filter_map(track).collect();
        gone.extend(
            state
                .tracks
                .values()
                .map(super::Entry::as_file)
                .filter(|t| !t.available && !listed.contains(&t.id)),
        );
        let now = Instant::now();
        let mut found_ids: Vec<TrackId> = came.new.clone();
        for (id, at) in lock(&inner.recently_added).iter() {
            if now.duration_since(*at) <= RELINK_WINDOW && !listed.contains(id) {
                found_ids.push(*id);
            }
        }
        let found: Vec<Arc<Track>> = found_ids
            .iter()
            .filter_map(track)
            .filter(|t| t.available)
            .collect();
        // For the files this scan found gone: every file the library has had for
        // longer, too. A file that was copied to another music folder first and
        // taken away afterwards (a move across disks, a collection brought to a new
        // drive), or one that is merely spelled otherwise now, is in the library as
        // a song of its own by the time the old one goes, with nothing of what the
        // listener did with the old one.
        let older: Vec<Arc<Track>> = if missing.is_empty() {
            Vec::new()
        } else {
            let recent: HashSet<TrackId> = found_ids.iter().copied().collect();
            state
                .tracks
                .values()
                .map(super::Entry::as_file)
                .filter(|t| t.available && !recent.contains(&t.id) && !listed.contains(&t.id))
                .collect()
        };
        let replaced: Vec<Arc<Track>> = came
            .replaced
            .iter()
            .filter_map(track)
            .filter(|t| t.available)
            .collect();
        let away: HashSet<i64> = state
            .roots
            .iter()
            .filter(|root| !root.online)
            .map(|root| root.id)
            .collect();
        (gone, found, older, replaced, away)
    };
    if gone.is_empty() || (found.is_empty() && older.is_empty() && replaced.is_empty()) {
        return relinked;
    }
    let confirmed: HashSet<TrackId> = missing.iter().copied().collect();
    let new: HashSet<TrackId> = came.new.iter().copied().collect();
    let paths: HashMap<TrackId, &Path> = gone.iter().map(|t| (t.id, t.path.as_path())).collect();
    // Tracks from elsewhere in the library are only taken if their file is really gone
    // (the "unavailable" flag may be stale); this scan's own were checked already.
    // Nor is anything handed to a file that is gone itself by now (it is "found"
    // or "there" only as far as the library knows: a file the walk met on a drive
    // that went a moment later, with the one that is missing).
    // Then not where the file that is there holds other audio (asked only of the
    // pairs that are left, as it may read the file).
    let sounds = SoundCheck::new(inner, cancel);
    let pairs: Vec<(TrackId, TrackId)> = match_relinks_unless(&gone, &found, |keep, there| {
        let really_gone = confirmed.contains(&keep.id)
            || paths.get(&keep.id).is_some_and(|path| file_is_gone(path));
        !really_gone || file_is_gone(&there.path) || sounds.differ(keep, there)
    });
    // What found no file among the new ones is looked for among the older ones (as
    // carefully: one file that is plainly the same, or none).
    let paired: HashSet<TrackId> = pairs.iter().map(|(keep, _)| *keep).collect();
    let unpaired: Vec<Arc<Track>> = gone
        .iter()
        .filter(|t| confirmed.contains(&t.id) && !paired.contains(&t.id))
        .cloned()
        .collect();
    // (There the file that is there keeps its row, which may be the song that is
    // playing, and takes over what was done with the one that went.)
    let mut absorbed = match_relinks_unless(&unpaired, &older, |gone, there| {
        file_is_gone(&there.path) || sounds.differ(gone, there)
    });
    // And the songs that are missing elsewhere among the files that were replaced: one
    // moved over a file that is read after its own folder was scanned was looked for
    // there while the library still had the old file in that place. (Not a song of a
    // folder that is away: its file is there still, for all that is known.)
    let missing_elsewhere: Vec<Arc<Track>> = gone
        .iter()
        .filter(|t| {
            !replaced.is_empty()
                && !confirmed.contains(&t.id)
                && !paired.contains(&t.id)
                && t.root_id.is_some_and(|root| !away.contains(&root))
                && file_is_gone(&t.path)
        })
        .cloned()
        .collect();
    absorbed.extend(match_relinks_unless(
        &missing_elsewhere,
        &replaced,
        |gone, there| file_is_gone(&there.path) || sounds.differ(gone, there),
    ));
    let mut moved: Vec<(TrackId, TrackId)> = Vec::new();
    let mut albums = HashSet::new();
    for chunk in pairs.chunks(SMALL_CHUNK) {
        let mut db = lock(&inner.db);
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        for &(keep, take) in chunk {
            match db.relink_track(keep, take) {
                Ok(Some(row)) => {
                    super::note_merged(inner, take, keep);
                    let mut state = lock(&inner.state);
                    state.remove(take);
                    // (What was corrected of the one may put the other on its album.)
                    super::loudness::insert_merged(&mut state, row, &mut albums);
                    relinked.done.insert(keep);
                    if confirmed.contains(&keep) && new.contains(&take) {
                        relinked.found_here.push(keep);
                    }
                    moved.push((keep, take));
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "could not relink a moved track"),
            }
        }
    }
    for chunk in absorbed.chunks(SMALL_CHUNK) {
        let mut db = lock(&inner.db);
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        for &(gone, keep) in chunk {
            match db.absorb_track(keep, gone) {
                Ok(Some(row)) => {
                    super::note_merged(inner, gone, keep);
                    let mut state = lock(&inner.state);
                    let left = state.remove(gone);
                    let now = super::loudness::insert_merged(&mut state, row, &mut albums);
                    if let Some(left) = left {
                        state.album_moved(left.album_key, now);
                    }
                    relinked.done.insert(gone);
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "could not hand a gone track's marks over"),
            }
        }
    }
    inner.forget_albums(&albums);
    if !cancel.load(Ordering::Relaxed) {
        sounds.keep_made(&moved);
    }
    relinked
}

/// [`relink_moved`] for as long as songs find files: of several copies of a song that
/// went while one came, the first takes that file, and the others are then copies of a
/// song that is there; and one that has its file again may have been what another was in
/// doubt with.
fn relink_all_moved(
    inner: &Inner,
    missing: &[TrackId],
    came: &Came,
    cancel: &AtomicBool,
) -> Relinked {
    let mut all = Relinked::default();
    loop {
        let left: Vec<TrackId> = missing
            .iter()
            .copied()
            .filter(|id| !all.done.contains(id))
            .collect();
        let again = relink_moved(inner, &left, came, cancel);
        if again.done.is_empty() {
            return all;
        }
        all.done.extend(again.done);
        all.found_here.extend(again.found_here);
    }
}

/// True if some track of the folder outside the scanned area — one that was in the
/// library before this scan and that `counts` as evidence — still has its file.
fn other_tracks_exist(
    inner: &Inner,
    root_id: i64,
    known: &HashMap<PathBuf, Known>,
    newest_before: TrackId,
    counts: impl Fn(TrackId) -> bool,
) -> bool {
    let sample: Vec<PathBuf> = lock(&inner.state)
        .tracks
        .values()
        .map(|entry| &entry.track)
        .filter(|t| {
            t.root_id == Some(root_id)
                && t.available
                && t.id <= newest_before
                && counts(t.id)
                && !known.contains_key(&t.path)
        })
        .take(LIVENESS_SAMPLE)
        .map(|t| t.path.clone())
        .collect();
    sample
        .iter()
        .any(|path| super::cue::backing_file(path).is_file())
}

/// The known files that a sheet covers now, and that the library has under another
/// spelling than the disk (letters in the other case, a composed letter in its other
/// form: the file was renamed and got its sheet since the last scan), each with the
/// tracks of the sheet. The old name still answers on such a disk: the file would be
/// taken for one that is there and was not looked at, and stay beside the sheet's
/// tracks for good.
fn covered_under_another_spelling<'a>(
    known: &'a HashMap<PathBuf, Known>,
    walk: &'a WalkResult,
) -> Vec<(&'a PathBuf, &'a Vec<PathBuf>)> {
    let not_met: Vec<&PathBuf> = known
        .keys()
        .filter(|path| {
            !walk.encountered.contains(*path)
                && !walk.superseded.contains_key(*path)
                && !walk.is_closed(path)
        })
        .collect();
    if not_met.is_empty() || walk.covered.is_empty() {
        return Vec::new();
    }
    let covered = Spellings::of(walk.covered.keys().map(PathBuf::as_path));
    not_met
        .into_iter()
        .filter_map(|path| {
            let now = covered.others_of(path).find(|now| same_file(path, now))?;
            Some((path, walk.covered.get(now)?))
        })
        .collect()
}

/// Handles tracks whose files were not found, and records the scan. Only called
/// after a walk that saw the whole scanned area.
///
/// The scan is recorded as of `began`, when it began, not as of now: each file was
/// looked at some time after that, and what changes in it from then on is for the
/// next scan to find (`changed_since`), however long this one went on. Recorded as
/// of its end, every change made while it ran, after its look at the file, was
/// taken for seen.
///
/// Returns whether the scan showed the folder to be the one the library knows (a
/// file known from before is there): only then does it mean anything that some other
/// file of the folder is not there.
#[allow(clippy::too_many_arguments)]
fn finish_scan(
    inner: &Inner,
    root_id: i64,
    root_path: &Path,
    full: bool,
    known: &HashMap<PathBuf, Known>,
    walk: &WalkResult,
    came: &Came,
    newest_before: TrackId,
    all_stored: bool,
    began: i64,
    cancel: &AtomicBool,
) -> bool {
    refresh_folder_art(inner, known, walk, cancel);

    // Which tracks each sheet has, going by the record of its reading, for the sheets
    // whose record is of the sheet and its file as the walk found them. A track of such
    // a sheet that the record does not list is none (it starts beyond the end of the
    // file, or the file is taken in alone), whatever the library still holds of it,
    // and whether the reading was in this scan or an earlier one.
    let given_by: HashMap<String, Vec<u32>> = {
        let records = lock(&inner.sheets_read);
        walk.sheet_states
            .iter()
            .filter_map(|(key, &(sheet, audio))| {
                let record = records.get(key)?;
                record
                    .is_of(sheet, audio)
                    .then(|| (key.clone(), record.tracks.clone()))
            })
            .collect()
    };
    // `Some(true)`: a track its sheet has; `Some(false)`: one it does not have; `None`:
    // not a sheet's track, or nothing is known (the sheet was not read as it is now).
    let given = |path: &Path| -> Option<bool> {
        let number = super::cue::track_number(path)?;
        let tracks = given_by.get(&sheet_key(super::cue::backing_file(path)))?;
        Some(tracks.contains(&number))
    };

    // What a sheet's tracks take the place of goes once they are really in (if the
    // sheet's file could not be read, or no track of the sheet lies within it, the old
    // track stays), and what the user gave it goes to them: the file to all of them, a
    // second sheet's track to the first sheet's track of its number.
    // A second sheet's track that has no such track to go to is simply not there any
    // more, once the first sheet was read as it is (whatever that gave: with no track
    // of it within the file, the file is there alone).
    let mut handovers: Vec<(TrackId, Vec<TrackId>)> = Vec::new();
    let mut outdone: HashSet<TrackId> = HashSet::new();
    let respelled = covered_under_another_spelling(known, walk);
    {
        let state = lock(&inner.state);
        for (path, replacements) in walk.superseded.iter().chain(respelled) {
            let Some(old) = known.get(path) else {
                continue;
            };
            if walk.encountered.contains(path) {
                continue;
            }
            let of_sheet = super::cue::sheet_of(path).is_some();
            let takers: Vec<&PathBuf> = replacements
                .iter()
                .filter(|r| given(r) == Some(true))
                .filter(|r| !of_sheet || r.file_name() == path.file_name())
                .collect();
            let heirs: Vec<TrackId> = takers.iter().filter_map(|r| state.id_of_path(r)).collect();
            if !heirs.is_empty() {
                handovers.push((old.id, heirs));
            } else if of_sheet && replacements.first().is_some_and(|r| given(r).is_some()) {
                outdone.insert(old.id);
            } else if !takers.is_empty() && takers.iter().all(|r| inner.is_removed(r)) {
                // The sheet has its tracks for this, and the user removed every one of
                // them from the library: what they would take the place of goes all
                // the same, with nobody to hand its places to. (Kept as a track that
                // is merely missing, it would be back as soon as a scan met the file
                // without its sheet.)
                handovers.push((old.id, Vec::new()));
            }
        }
    }
    let handed_over = inner.hand_over(&handovers, cancel);
    let replaced: HashSet<TrackId> = handovers.iter().map(|(old, _)| *old).collect();

    // Missing: known, not seen by the walk, and confirmed absent by asking for the file
    // itself. A file that exists but was not visited (or cannot be examined) is left
    // exactly as it is. Also missing: the tracks a sheet does not have (see above).
    // Missing as well: a file that still answers to the name the library has for it,
    // on a disk that does not tell that name from the one it has now (letters in the
    // other case, a composed letter in its other form), and that is in the library
    // under its name of now. There it is a song of its own; the old one would
    // otherwise stay beside it for good, with all the listener did with it.
    // The name of now is the one the walk met the file under: what the system says
    // the old path really is tells it on some systems only, and of a sheet's track on
    // none (see `Spellings`). What the system says does tell, everywhere, where a link
    // leads: a file reached through a link that is not followed any more (it leads
    // into music that is scanned where it is) is in the library where it really lies.
    // (The spellings are made when first asked for, which is seldom: what the walk
    // met of the known files, and what this scan took in.)
    let met = std::cell::OnceCell::new();
    let respelled = |path: &Path| -> bool {
        let elsewhere = super::resolved(path).is_ok_and(|real| {
            let state = lock(&inner.state);
            let (now, _) = state.library_path(&real);
            now != path && state.id_of_path(&now).is_some()
        });
        if elsewhere {
            return true;
        }
        let met = met.get_or_init(|| {
            let state = lock(&inner.state);
            Spellings::of(
                walk.encountered.iter().map(PathBuf::as_path).chain(
                    came.new
                        .iter()
                        .filter_map(|id| state.tracks.get(id))
                        .map(|entry| entry.track.path.as_path()),
                ),
            )
        });
        let file = super::cue::backing_file(path);
        met.others_of(path)
            .any(|now| same_file(file, super::cue::backing_file(now)))
    };
    let no_track_of_its_sheet =
        |path: &Path, id: TrackId| given(path) == Some(false) || outdone.contains(&id);
    let not_there = |path: &Path| file_is_gone(path) || respelled(path);
    // Never missing: what lies where the walk was not let in. It was not seen, and
    // that is all that is known of it.
    let mut missing: Vec<(&Path, TrackId)> = known
        .iter()
        .filter(|(path, known)| {
            !replaced.contains(&known.id)
                && !walk.is_closed(path)
                && (no_track_of_its_sheet(path, known.id)
                    || (!walk.encountered.contains(*path) && not_there(path)))
        })
        .map(|(path, known)| (path.as_path(), known.id))
        .collect();
    inner.step_in("missing files found");

    let root_present = root_path.is_dir();
    let mut relinked = 0;
    let mut found_here: Vec<TrackId> = Vec::new();
    let mut held = SoundsHeld::default();
    if root_present {
        let ids: Vec<TrackId> = missing.iter().map(|(_, id)| *id).collect();
        let again = relink_all_moved(inner, &ids, came, cancel);
        relinked = again.done.len();
        missing.retain(|(_, id)| !again.done.contains(id));
        found_here = again.found_here;
        let left: Vec<TrackId> = missing.iter().map(|(_, id)| *id).collect();
        held = sounds_held(inner, &left, &came.new, cancel);
    }

    // Is this the folder we know? Evidence is a file that was already known and is still
    // there, or one that this scan found again in the folder under a new name. Without
    // any, the path is treated like an offline folder — and stays in doubt
    // (`unconfirmed_after`) until a track from before that moment is seen again: files
    // that have appeared at the path since are known too by then, but they prove nothing
    // about the old ones. (One found again under new tags and a new name, by its sound,
    // lets its own song go, not the others: see `sounds_held`. Nor does a song of which
    // another music folder has a copy show anything: the copy takes over what was done
    // with it, see `relink_moved`, and is there whether this folder's drive is or not.)
    let unconfirmed = lock(&inner.state)
        .root(root_id)
        .and_then(|root| root.unconfirmed_after);
    let counts = |id: TrackId| unconfirmed.is_none_or(|limit| id <= limit);
    // All of it is asked now, after the missing files were found gone, and of the
    // folder as it is now: what the walk saw earlier may have gone with its drive
    // since (see `is_there_now`), and would then show nothing about the files that
    // are not there.
    //
    // What the walk itself shows of files that were known, among those `counts` holds
    // for: one still where it was, one that a sheet now covers (found where it was),
    // or what a sheet's track that has gone came from.
    let seen_by_walk = |counts: &dyn Fn(TrackId) -> bool| {
        walk.encountered
            .iter()
            .chain(walk.covered.keys())
            .filter(|path| known.get(*path).is_some_and(|known| counts(known.id)))
            .any(|path| is_there_now(path))
            || missing.iter().any(|(path, id)| {
                counts(*id)
                    && known
                        .get(*path)
                        .is_some_and(|k| sheet_left_traces(path, k, walk))
            })
    };
    // Of the missing tracks whose file the scan found again in the folder, one that
    // `counts` holds for and whose file is there.
    let found_again = |counts: &dyn Fn(TrackId) -> bool| {
        found_here.iter().any(|id| {
            counts(*id) && {
                let path = lock(&inner.state)
                    .tracks
                    .get(id)
                    .map(|entry| entry.track.path.clone());
                path.is_some_and(|path| is_there_now(&path))
            }
        })
    };
    let proof = || {
        root_present
            && (found_again(&counts)
                || seen_by_walk(&counts)
                || other_tracks_exist(inner, root_id, known, newest_before, counts))
    };
    let alive = missing.is_empty() || proof();
    // (With nothing missing no proof was asked for; a whole scan wants it below.)
    let by_its_tracks = if missing.is_empty() {
        full && proof()
    } else {
        alive
    };
    // A folder in doubt is so about the tracks from before the doubt began. Those added
    // since were found in the folder as it has been since: for them, a file known
    // since then that is still there (or found again in it) shows that it is that
    // folder, and one of them that has gone is gone (not kept as unavailable for ever).
    let alive_since = root_present
        && unconfirmed.is_some_and(|limit| {
            let since = |id: TrackId| id > limit;
            found_again(&since) || seen_by_walk(&since)
        });
    // (A song whose sound came in this scan under other tags is not in doubt: its file
    // is plainly not lost with a drive, though the folder is not known by it.)
    let in_doubt = |id: TrackId| {
        !alive
            && !(alive_since && unconfirmed.is_some_and(|limit| id > limit))
            && !held.in_scan.contains(&id)
    };
    // A scoped scan that simply found nothing missing says nothing about the folder.
    // Nor does a whole scan that was not let into part of it, unless it saw one of the
    // files the doubt is about: the others may all lie where it could not look. Nor one
    // that saw none of them while files the listener removed from the library are not
    // there: the songs that were missing are gone from the library, and what is said
    // of the folder is about their files (see `forget_removed_that_are_gone`).
    let nothing_awaited =
        || walk.closed.is_empty() && inner.removed_that_are_gone(root_path).is_empty();
    let verdict = match (alive, unconfirmed) {
        (false, None) => Some(Some(newest_before)),
        (true, Some(_))
            if !missing.is_empty() || (full && (by_its_tracks || nothing_awaited())) =>
        {
            Some(None)
        }
        _ => None,
    };
    if let Some(mark) = verdict {
        let db = lock(&inner.db);
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        match db.set_root_unconfirmed(root_id, mark) {
            Ok(()) => {
                if let Some(root) = lock(&inner.state).root_mut(root_id) {
                    root.unconfirmed_after = mark;
                }
            }
            Err(err) => tracing::warn!(%err, "could not record the state of a music folder"),
        }
    }
    if !alive {
        tracing::info!(
            tracks = missing.len(),
            "none of the known files of a music folder were found; keeping its tracks as unavailable"
        );
    }
    // A file is asked for once more before anything is done with its song. It was found
    // gone some time ago (sounds may have been read since), and whether its drive is
    // away was asked after that: a drive that came back in between (a network volume
    // that was lost for a moment) is not away, and the file is where it was.
    let candidates: Vec<(TrackId, bool)> = missing
        .iter()
        .filter_map(|(path, id)| {
            let keep = in_doubt(*id)
                || behind_broken_symlink(path, root_path)
                || held.to_keep.contains(id);
            (no_track_of_its_sheet(path, *id) || not_there(path)).then_some((*id, keep))
        })
        .collect();
    let (unavailable, removed) = inner.retire_missing(&candidates, cancel);
    if root_present && removed > 0 {
        // A song that was in doubt with one that has left the library now may be plain:
        // looked at here, and not by whichever scan comes next (or, once what was found
        // is no longer new, by none).
        let ids: Vec<TrackId> = missing.iter().map(|(_, id)| *id).collect();
        relinked += relink_all_moved(inner, &ids, came, cancel).done.len();
    }
    if relinked + unavailable + removed + handed_over > 0 {
        tracing::info!(
            relinked,
            unavailable,
            removed,
            handed_over,
            "missing files handled"
        );
    }

    // What is concluded with no track to judge by (a sheet's record, a file whose song
    // the user removed: see `scan_root`) is concluded from a file's not being there
    // all the same, and wants the same proof that the folder is the one known. A
    // removed song's file that is where it was is such proof too (not for a folder in
    // doubt: the file may have come since), if it is there still.
    let shown = by_its_tracks
        || (alive
            && root_present
            && unconfirmed.is_none()
            && walk.removed_met.iter().any(|path| is_there_now(path)));
    // Sheets of this folder that the whole walk did not meet are gone: so is their
    // record. (Not that of a sheet behind a link that leads nowhere just now: it is
    // away with its drive, as its tracks are. Nor that of one where the walk was not
    // let in.)
    if full && shown {
        let gone: Vec<String> = lock(&inner.sheets_read)
            .keys()
            .filter(|key| {
                let sheet = Path::new(key);
                sheet.starts_with(root_path)
                    && !walk.sheets.contains(*key)
                    && !walk.is_closed(sheet)
            })
            .cloned()
            .collect();
        let gone: Vec<String> = gone
            .into_iter()
            .filter(|key| !behind_broken_symlink(Path::new(key), root_path))
            .collect();
        if !gone.is_empty() {
            let mut read = lock(&inner.sheets_read);
            for key in &gone {
                read.remove(key);
            }
            inner.sheets_dirty.store(true, Ordering::Release);
        }
    }

    // The scan is recorded as one that saw the folder, unless songs of the library lie
    // where it was not let in (or all of the folder does): what changed there since
    // the last scan that did see them is looked for by its time (`changed_since`), and
    // would be passed over once they can be seen again. Nor is it recorded when
    // something it read could not be written (`all_stored`): the files it read for
    // that time alone would not be read again, with what was read of them lost.
    // (What is read again for the rules of old text does not go by this record: see
    // `TEXT_RULES`.)
    let all_seen = walk.closed.is_empty()
        || !(walk.is_closed(root_path) || known.keys().any(|path| walk.is_closed(path)));
    if full && alive && all_seen && all_stored {
        let db = lock(&inner.db);
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        match db.set_root_scanned(root_id, began) {
            Ok(()) => {
                if let Some(root) = lock(&inner.state).root_mut(root_id) {
                    root.last_scan_at = Some(began);
                }
                inner.scan.read_as.forget_until(root_path, began);
            }
            Err(err) => tracing::warn!(%err, "could not record the scan time"),
        }
    }
    shown
}

/// Whether the folder `dir` is there with something in it. Of a file opened by itself
/// that is not there any more, only such a folder shows that it was deleted: a folder
/// that is gone may be a drive that is away, and so may one that is there and lists
/// nothing (the mount point a drive leaves behind, for a file that lay at its top).
fn lists_something(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.any(|entry| entry.is_ok()))
}

/// Checks files that were registered individually: those outside every music folder,
/// and those inside one that its scan does not visit (hidden directories). Like a
/// folder's scan it reads again a file that changed, and one that did not when its
/// text is to be read again (see `reads_again`).
fn scan_loose(inner: &Inner, cancel: &AtomicBool) {
    let loose: Vec<Arc<Track>> = {
        let state = lock(&inner.state);
        state
            .tracks
            .values()
            .map(|entry| &entry.track)
            .filter(|t| {
                t.root_id.is_none()
                    && state
                        .root_containing(&t.path)
                        .is_none_or(|root| !is_walkable(&root.path, &t.path))
            })
            .cloned()
            .collect()
    };
    if loose.is_empty() {
        return;
    }
    let owed: HashSet<TrackId> = lock(&inner.text_owed).clone();
    let folder_art: FolderArt = Mutex::new(HashMap::new());
    let mut files = Vec::new();
    let mut back = Vec::new();
    let mut gone: Vec<(TrackId, bool)> = Vec::new();
    // Tracks of CUE sheets (registered from a playlist that names them) are looked at
    // sheet by sheet.
    let mut of_sheets: BTreeMap<PathBuf, Vec<Arc<Track>>> = BTreeMap::new();
    let mut sheets_read = Vec::new();
    for track in loose {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        if let Some(sheet) = super::cue::sheet_of(&track.path) {
            of_sheets
                .entry(sheet.to_path_buf())
                .or_default()
                .push(track);
            continue;
        }
        match fs::metadata(&track.path) {
            Ok(meta) if meta.is_file() => {
                inner.counters.files_found.fetch_add(1, Ordering::Relaxed);
                let (size, mtime) = (meta.len(), mtime_ns(&meta));
                let changed = size != track.file_size || mtime != track.mtime_ns;
                // (For its text alone, not a file that could not be read as it is.)
                let again = !changed
                    && reads_again(&track, &owed)
                    && found_unusable(inner, &track.path, size, mtime).is_none();
                if changed || again {
                    match read_file(inner, &track.path, size, mtime, &folder_art) {
                        Ok(file) => files.push(file),
                        Err(ReadError::Unsupported(_)) => {
                            inner.counters.unsupported.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(ReadError::Failed(_)) => {
                            inner.counters.errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else if !track.available {
                    back.push(track.id);
                }
                inner.counters.files_done.fetch_add(1, Ordering::Relaxed);
            }
            _ if file_is_gone(&track.path) => {
                // A vanished folder may be an unplugged drive: keep the track. Only a
                // file missing from a folder that is still there, with something in
                // it, is taken as deleted.
                let deleted = track.path.parent().is_some_and(lists_something);
                gone.push((track.id, !deleted));
            }
            // The file cannot be examined right now (permissions, I/O error): that says
            // nothing about whether it exists, so the track is left as it is.
            _ => {}
        }
    }
    for (sheet_path, tracks) in &of_sheets {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        check_loose_sheet(
            inner,
            sheet_path,
            tracks,
            &owed,
            &folder_art,
            LooseOutcome {
                files: &mut files,
                back: &mut back,
                gone: &mut gone,
                sheets_read: &mut sheets_read,
            },
        );
    }
    let mut came = Came {
        new: Vec::new(),
        replaced: replaced_by(inner, &files),
    };
    let committed = inner.commit_scanned(files, &back, None, Some(cancel));
    came.replaced
        .retain(|id| committed.iter().any(|(stored, _)| stored == id));
    record_sheets_read(inner, sheets_read);
    inner
        .counters
        .tracks_updated
        .fetch_add(committed.len() as u64, Ordering::Relaxed);
    let gone = hand_loose_to_copies(inner, gone, &came, cancel);
    inner.retire_missing(&gone, cancel);
    inner.reload_playlists();
    inner.publish();
    // (An album that some songs left and others are still on is none that went.)
    lock(&inner.state).moved_albums.clear();
    inner.save_sheet_records();
    inner.save_text_owed();
}

/// A file opened by itself that is gone from its folder may have been moved into a
/// music folder, where a scan took it in as a new song: what was done with it
/// (plays, marks, playlists) goes over to that one, plainly the same file (as a moved
/// file is told, and not where its sound is known to be other), and the old one is
/// not retired with all of it. Gives back what is still to be retired.
///
/// Whatever its folder shows: the file moved may have been the last one in it (the
/// folder lists nothing now, and the song would be kept, see `lists_something`), or
/// its folder may have been moved whole. It is looked for as a music folder's songs are
/// (`relink_moved`): among the files that have just come first, and only then among
/// those that have been there for long. (Looked for among all of them at once, a file
/// moved to where an older copy of it lay was in doubt between the two, and went with
/// all that was done with it.) The other way round, a music folder's song may have been
/// moved over one of the files opened by themselves (`came`).
fn hand_loose_to_copies(
    inner: &Inner,
    gone: Vec<(TrackId, bool)>,
    came: &Came,
    cancel: &AtomicBool,
) -> Vec<(TrackId, bool)> {
    if gone.is_empty() && came.replaced.is_empty() {
        return gone;
    }
    let ids: Vec<TrackId> = gone.iter().map(|(id, _)| *id).collect();
    let handed = relink_all_moved(inner, &ids, came, cancel).done;
    gone.into_iter()
        .filter(|(id, _)| !handed.contains(id))
        .collect()
}

/// Where `check_loose_sheet` puts what it finds (see `scan_loose`).
struct LooseOutcome<'a> {
    /// Tracks read again.
    files: &'a mut Vec<ScannedFile>,
    /// Tracks that are there again.
    back: &'a mut Vec<TrackId>,
    /// Tracks that are gone: `(track, keep it)`.
    gone: &'a mut Vec<(TrackId, bool)>,
    /// Sheets read, to be recorded once their tracks are in.
    sheets_read: &'a mut Vec<SheetRead>,
}

/// Looks at the individually registered tracks of one CUE sheet: they are read again
/// when the sheet or its file changed since the sheet was read (by its record, as for
/// a music folder's sheets), are back when they were unavailable, and are gone when the
/// sheet, its file or the track in it is. What cannot be examined is left as it is.
/// They are read again, too, when the text of one of them is to be (`owed`, see
/// `reads_again`).
fn check_loose_sheet(
    inner: &Inner,
    sheet_path: &Path,
    tracks: &[Arc<Track>],
    owed: &HashSet<TrackId>,
    folder_art: &FolderArt,
    out: LooseOutcome<'_>,
) {
    let counters = &inner.counters;
    let mut all_gone = |keep: bool| out.gone.extend(tracks.iter().map(|t| (t.id, keep)));
    let read =
        fs::metadata(sheet_path).and_then(|meta| Ok((meta, super::cue::read_checked(sheet_path)?)));
    let (sheet_meta, sheet) = match read {
        Ok((meta, Some(sheet))) => (meta, sheet),
        // Not a sheet any more.
        Ok((_, None)) => return all_gone(false),
        Err(err) if is_absent(&err) => {
            // A vanished folder may be an unplugged drive, and so may one that lists
            // nothing: its tracks are kept.
            let deleted = sheet_path.parent().is_some_and(lists_something);
            return all_gone(!deleted);
        }
        Err(_) => return,
    };
    let audio = match super::cue::audio_of_checked(sheet_path, &sheet) {
        Ok(Some(audio)) => audio,
        Ok(None) => return all_gone(false),
        Err(_) => return,
    };
    let audio_meta = match fs::metadata(&audio) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return all_gone(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return all_gone(false),
        Err(_) => return,
    };
    counters
        .files_found
        .fetch_add(tracks.len() as u64, Ordering::Relaxed);
    counters
        .files_done
        .fetch_add(tracks.len() as u64, Ordering::Relaxed);
    let (sheet_now, audio_now) = (Stamp::of(&sheet_meta), Stamp::of(&audio_meta));
    let (size, audio_mtime) = (audio_now.size, audio_now.mtime_ns);
    let key = sheet_key(sheet_path);
    let record = lock(&inner.sheets_read)
        .get(&key)
        .filter(|record| record.is_of(sheet_now, audio_now))
        .cloned();
    // Read as it is, a sheet is read again only for the text of a track that the
    // reading gives (one it does not give would be no different for it), and not
    // while its file could not be read as it is.
    let for_text = |record: &super::SheetRecord| {
        tracks.iter().any(|track| {
            reads_again(track, owed)
                && super::cue::track_number(&track.path)
                    .is_some_and(|number| record.tracks.contains(&number))
        }) && found_unusable(inner, &audio, size, audio_mtime).is_none()
    };
    if let Some(record) = record.filter(|record| !for_text(record)) {
        // As it was read: the tracks it gave are there, the others are none.
        for track in tracks {
            let given = super::cue::track_number(&track.path)
                .is_some_and(|number| record.tracks.contains(&number));
            if !given {
                out.gone.push((track.id, false));
            } else if !track.available {
                out.back.push(track.id);
            }
        }
        return;
    }
    let read = match read_sheet(inner, sheet_path, &audio, size, audio_mtime, folder_art) {
        Ok(read) => read,
        Err(ReadError::Unsupported(_)) => {
            counters.unsupported.fetch_add(1, Ordering::Relaxed);
            return;
        }
        Err(ReadError::Failed(_)) => {
            counters.errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let given = read
        .iter()
        .filter_map(|file| super::cue::track_number(&file.path))
        .collect();
    let record = super::SheetRecord::new(sheet_now, audio_now, given);
    let mut read = read;
    let mut states = Vec::new();
    for track in tracks {
        match read.iter().position(|file| file.path == track.path) {
            Some(at) => {
                let file = read.swap_remove(at);
                states.push((file.path.clone(), file.mtime_ns));
                out.files.push(file);
            }
            // Not a track of the sheet as it is now (or not within its file).
            None => out.gone.push((track.id, false)),
        }
    }
    out.sheets_read.push((key, record, states));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ReplayGainTags;

    #[test]
    fn which_links_lead_too_far() {
        let root = Path::new("/Users/me/Music/Library");
        let home = Some(Path::new("/Users/me"));
        // Up and out: the folder itself, anything above it, the home folder and
        // above, the top of the disk.
        for target in [
            "/",
            "/Users",
            "/Users/me",
            "/Users/me/Music",
            "/Users/me/Music/Library",
        ] {
            assert!(
                link_leads_too_far(Path::new(target), root, home),
                "{target}"
            );
        }
        // Somewhere else: another folder, another drive, a folder beside it.
        for target in [
            "/Volumes/NAS/Music",
            "/Users/me/Music/Other",
            "/Users/me/Downloads/album",
            "/Users/me/Music/Library/sub",
            "/Users/other/Music",
        ] {
            assert!(
                !link_leads_too_far(Path::new(target), root, home),
                "{target}"
            );
        }
        // A music folder outside the home folder, and no home folder known.
        let external = Path::new("/Volumes/Disk/Music");
        assert!(link_leads_too_far(
            Path::new("/Volumes/Disk"),
            external,
            None
        ));
        assert!(!link_leads_too_far(
            Path::new("/Users/me/Music"),
            external,
            home
        ));
        assert!(link_leads_too_far(Path::new("/Users"), external, home));
    }

    fn track(id: TrackId, path: &str, title: &str, size: u64, duration_ms: u64) -> Arc<Track> {
        Arc::new(Track {
            id,
            path: PathBuf::from(path),
            root_id: Some(1),
            available: true,
            title: title.into(),
            artist: "Artist".into(),
            album_artist: String::new(),
            album: "Album".into(),
            album_key: 1,
            disc_no: None,
            track_no: None,
            year: None,
            genre: String::new(),
            credits: None,
            duration_ms,
            codec: "MP3".into(),
            container: "MP3".into(),
            sample_rate: 44_100,
            channels: 2,
            bit_depth: None,
            bitrate_kbps: None,
            file_size: size,
            mtime_ns: 0,
            replaygain: ReplayGainTags::default(),
            measured: None,
            unmeasurable: false,
            check: None,
            art_id: None,
            favorite: false,
            rating: 0,
            play_count: 0,
            last_played_at: None,
            added_at: 0,
        })
    }

    #[test]
    fn relink_requires_same_size_and_tags() {
        let missing = [track(1, "/m/a/old.mp3", "Song", 100, 5000)];
        let same = [track(9, "/m/b/new.mp3", "Song", 100, 5000)];
        assert_eq!(match_relinks(&missing, &same), [(1, 9)]);
        let other_size = [track(9, "/m/b/new.mp3", "Song", 101, 5000)];
        assert!(match_relinks(&missing, &other_size).is_empty());
        let other_title = [track(9, "/m/b/new.mp3", "Other", 100, 5000)];
        assert!(match_relinks(&missing, &other_title).is_empty());
        let other_duration = [track(9, "/m/b/new.mp3", "Song", 100, 5001)];
        assert!(match_relinks(&missing, &other_duration).is_empty());
    }

    /// A file of the same size, length and tags is the song that went unless the two
    /// are known to sound different; a file of another size with other tags is not
    /// taken by its sound alone, however alike.
    #[test]
    fn a_file_alike_in_all_but_its_sound_is_not_taken() {
        let missing = [track(1, "/m/a/old.mp3", "Song", 100, 20_000)];
        let moved = [track(9, "/m/b/new.mp3", "Song", 100, 20_000)];
        assert_eq!(
            match_relinks_unless(&missing, &moved, |_, _| false),
            [(1, 9)]
        );
        assert!(match_relinks_unless(&missing, &moved, |_, _| true).is_empty());
        // Asked about the two of the pair, the one that went first.
        let asked = std::cell::RefCell::new(Vec::new());
        match_relinks_unless(&missing, &moved, |gone, there| {
            asked.borrow_mut().push((gone.id, there.id));
            false
        });
        assert_eq!(asked.into_inner(), [(1, 9)]);
        let retagged = [track(9, "/m/b/new.mp3", "Other", 150, 20_000)];
        assert!(match_relinks_unless(&missing, &retagged, |_, _| false).is_empty());
    }

    #[test]
    fn untagged_file_can_be_relinked_after_rename() {
        // The title of an untagged file is its file stem and changes with the rename.
        let missing = [track(1, "/m/demo take 1.wav", "demo take 1", 100, 5000)];
        let new = [track(9, "/m/demo final.wav", "demo final", 100, 5000)];
        assert_eq!(match_relinks(&missing, &new), [(1, 9)]);
    }

    #[test]
    fn ambiguous_matches_are_left_alone_unless_names_decide() {
        let missing = [
            track(1, "/m/a/one.mp3", "Song", 100, 5000),
            track(2, "/m/a/two.mp3", "Song", 100, 5000),
        ];
        // Two identical candidates with unrelated names: no safe pairing.
        let renamed = [
            track(8, "/m/b/x.mp3", "Song", 100, 5000),
            track(9, "/m/b/y.mp3", "Song", 100, 5000),
        ];
        assert!(match_relinks(&missing, &renamed).is_empty());
        // Moved to another folder with the names kept: paired by name.
        let moved = [
            track(8, "/m/b/two.mp3", "Song", 100, 5000),
            track(9, "/m/b/one.mp3", "Song", 100, 5000),
        ];
        let mut pairs = match_relinks(&missing, &moved);
        pairs.sort();
        assert_eq!(pairs, [(1, 9), (2, 8)]);
        // Two that went, copies of one song, and one that is there: it is what both were.
        let one = [track(9, "/m/b/new.mp3", "Song", 100, 5000)];
        assert_eq!(match_relinks(&missing, &one), [(1, 9), (2, 9)]);
        let one = [track(9, "/m/b/two.mp3", "Song", 100, 5000)];
        assert_eq!(match_relinks(&missing, &one), [(2, 9), (1, 9)]);
        // Not with nothing but their length to say that they were one song.
        let untitled = [
            track(1, "/m/a/take 1.wav", "take 1", 100, 5000),
            track(2, "/m/a/take 2.wav", "take 2", 100, 5000),
        ];
        let one = [track(9, "/m/b/take 3.wav", "take 3", 100, 5000)];
        assert!(match_relinks(&untitled, &one).is_empty());
        // One missing track but two copies of it: ambiguous.
        let copies = [
            track(8, "/m/b/copy1.mp3", "Song", 100, 5000),
            track(9, "/m/b/copy2.mp3", "Song", 100, 5000),
        ];
        assert!(match_relinks(&missing[..1], &copies).is_empty());
    }

    #[test]
    fn nested_directories_are_pruned() {
        let dirs: BTreeSet<PathBuf> = ["/m/a/b", "/m/a", "/m/c", "/m/ab"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(
            prune_nested(dirs),
            [
                PathBuf::from("/m/a"),
                PathBuf::from("/m/ab"),
                PathBuf::from("/m/c")
            ]
        );
    }

    /// What a path that merely answers is another spelling of is told by the paths the
    /// walk met (the disk's own spelling), not by asking the system what the path
    /// really is: letters in another case, composed letters in their other form, a
    /// sheet's track (no file to ask about) as much as a file. The spelling the walk
    /// met is no other spelling of itself.
    #[test]
    fn another_spelling_is_told_by_what_the_walk_met() {
        let met = [
            "/m/IU/song a.wav",
            "/m/IU/Live.cue/01",
            "/m/Beyonc\u{e9}/halo.flac",
            "/m/b/other.wav",
        ];
        let spellings = Spellings::of(met.iter().map(Path::new));
        let others = |path: &str| -> Vec<String> {
            spellings
                .others_of(Path::new(path))
                .map(|other| other.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(others("/m/iu/song a.wav"), ["/m/IU/song a.wav"]);
        assert_eq!(others("/m/iu/live.cue/01"), ["/m/IU/Live.cue/01"]);
        assert_eq!(
            others("/m/Beyonce\u{301}/halo.flac"),
            ["/m/Beyonc\u{e9}/halo.flac"]
        );
        assert!(others("/m/IU/song a.wav").is_empty());
        assert!(others("/m/iu/song b.wav").is_empty());
        assert!(others("/m/iu/live.cue/02").is_empty());
        assert!(others("/m/iu").is_empty());
    }

    /// A folder asked for under a spelling the disk does not keep is told by the
    /// listing of the folder above it, which has the disk's names, whether or not the
    /// folder answers to the name asked.
    #[test]
    fn a_folders_other_spelling_is_told_by_the_listing_above_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("IU/Album")).unwrap();
        fs::create_dir_all(dir.path().join("Beyonc\u{e9}")).unwrap();
        let mut listings = Listings::default();
        assert!(listings.spell_otherwise(&dir.path().join("iu")));
        assert!(!listings.spell_otherwise(&dir.path().join("IU")));
        assert!(!listings.spell_otherwise(&dir.path().join("IU/Album")));
        assert!(listings.spell_otherwise(&dir.path().join("IU/album")));
        assert!(!listings.spell_otherwise(&dir.path().join("other")));
        // A composed letter and its other form. (Most disks keep the name as it was
        // made, some in the decomposed form whatever was asked.)
        let (composed, decomposed) = ("Beyonc\u{e9}", "Beyonce\u{301}");
        let kept_as_made = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name() == composed);
        let (listed, other) = if kept_as_made {
            (composed, decomposed)
        } else {
            (decomposed, composed)
        };
        assert!(!listings.spell_otherwise(&dir.path().join(listed)));
        assert!(listings.spell_otherwise(&dir.path().join(other)));
        // Nothing is listed above a path that has no folder above it.
        assert!(!listings.spell_otherwise(Path::new("/")));
        assert!(!listings.spell_otherwise(&dir.path().join("gone/iu")));
    }

    /// Two paths are one file when both answer with the same file: under one name,
    /// under two names of one file, and (where the disk does not tell them apart)
    /// under names that differ in the case of their letters. Two files are two, and a
    /// path that does not answer is no file.
    #[test]
    fn one_file_is_told_from_two_by_the_file_not_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("Song.wav");
        let other = dir.path().join("other.wav");
        fs::write(&song, b"one").unwrap();
        fs::write(&other, b"one").unwrap();
        assert!(same_file(&song, &song));
        assert!(!same_file(&song, &other));
        assert!(!same_file(&song, &dir.path().join("gone.wav")));
        assert!(!same_file(&dir.path().join("gone.wav"), &song));
        #[cfg(unix)]
        {
            let second_name = dir.path().join("linked.wav");
            fs::hard_link(&song, &second_name).unwrap();
            assert!(same_file(&song, &second_name));
        }
        // Whether `song.wav` is `Song.wav` is the disk's to say.
        let lower = dir.path().join("song.wav");
        assert_eq!(same_file(&song, &lower), lower.exists());
    }

    /// A sheet's track whose audio file cannot be examined just now is not gone; one
    /// whose file is gone (a link to nothing), or no longer in the sheet, is.
    #[cfg(unix)]
    #[test]
    fn a_sheet_track_is_gone_only_when_that_is_known() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sheet = dir.path().join("Album.cue");
        fs::write(
            &sheet,
            "FILE \"image.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
        )
        .unwrap();
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("image.flac"), b"x").unwrap();
        std::os::unix::fs::symlink(closed.join("image.flac"), dir.path().join("image.flac"))
            .unwrap();
        let track = super::super::cue::track_path(&sheet, 1);
        assert!(!file_is_gone(&track));
        assert!(file_is_gone(&super::super::cue::track_path(&sheet, 2)));
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let entered = fs::metadata(closed.join("image.flac")).is_ok();
        let gone = file_is_gone(&track);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        if !entered {
            assert!(!gone, "not known to be gone");
        }
        fs::remove_file(closed.join("image.flac")).unwrap();
        assert!(file_is_gone(&track), "a link to nothing");
    }

    /// A sheet's track lasts to the next one's start, at most to the end of the audio;
    /// one beyond the end is none; the last, of audio of unknown length, is kept with
    /// its length unknown.
    #[test]
    fn how_long_a_sheets_track_is() {
        let s = |seconds: u64| seconds * 75; // CD frames
        assert_eq!(sheet_track_length(s(0), Some(s(60)), 300_000), Some(60_000));
        assert_eq!(sheet_track_length(s(240), None, 300_000), Some(60_000));
        assert_eq!(
            sheet_track_length(s(240), Some(s(400)), 300_000),
            Some(60_000),
            "to the end of the audio"
        );
        assert_eq!(sheet_track_length(s(300), Some(s(400)), 300_000), None);
        assert_eq!(sheet_track_length(s(400), None, 300_000), None);
        // Audio of unknown length: the next start is taken as written, the last runs
        // to the end with no length known.
        assert_eq!(sheet_track_length(s(240), Some(s(400)), 0), Some(160_000));
        assert_eq!(sheet_track_length(s(240), None, 0), Some(0));
    }

    /// Of a directory's entries, those the scan is not let into are told: a closed
    /// directory, a link to one. With none, nothing is told.
    #[cfg(unix)]
    #[test]
    fn closed_entries_are_told_from_the_others() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("top");
        let outside = dir.path().join("outside");
        fs::create_dir_all(top.join("open")).unwrap();
        fs::create_dir_all(top.join("closed")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(top.join("file.flac"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, top.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("nowhere"), top.join("dangling")).unwrap();
        assert_eq!(closed_entries_of(&top), None, "all of it can be read");

        let shut = [top.join("closed"), outside.clone()];
        for path in &shut {
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        let readable_anyway = fs::read_dir(&shut[0]).is_ok();
        let found = closed_entries_of(&top);
        for path in &shut {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        if readable_anyway {
            eprintln!("note: test skipped: this user can read directories without permission");
            return;
        }
        let mut found = found.expect("two closed entries");
        found.sort();
        assert_eq!(found, [top.join("closed"), top.join("link")]);
        assert_eq!(closed_entries_of(&dir.path().join("nowhere")), None);
    }

    /// A file that cannot be opened when its print is to be made is passed over, and
    /// the pass says that it left one: it is asked again another time. (The pass said
    /// it had got through all, and nothing asked again until a scan brought a file.)
    #[cfg(unix)]
    #[test]
    fn a_pass_over_the_prints_tells_of_a_file_it_could_not_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        let song = music.join("song.wav");
        super::super::tests::write_wav(&song);
        let data_dir = dir.path().join("data");
        let (library, _) = super::super::Library::open(super::super::LibraryPaths {
            data_dir: data_dir.clone(),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        let other = rusqlite::Connection::open(data_dir.join("library.db")).unwrap();
        let rows = || -> i64 {
            other
                .query_row("SELECT COUNT(*) FROM prints", [], |row| row.get(0))
                .unwrap()
        };
        // The scan thread goes through the files itself once the scan is done: after
        // that it reads none until another scan.
        let deadline = Instant::now() + Duration::from_secs(30);
        while rows() == 0 {
            assert!(Instant::now() < deadline, "the first pass was not made");
            std::thread::sleep(Duration::from_millis(20));
        }

        fs::set_permissions(&song, fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = fs::File::open(&song).is_ok();
        other.execute("DELETE FROM prints", []).unwrap();
        let closed = fill_prints(&library.inner, &|| false);
        let rows_closed = rows();
        fs::set_permissions(&song, fs::Permissions::from_mode(0o644)).unwrap();
        if readable_anyway {
            eprintln!("note: test skipped: this user can open files without permission");
            return;
        }
        assert_eq!(closed, PrintsPass::LeftSome, "a file was left");
        assert_eq!(rows_closed, 0, "and nothing was recorded of it");
        assert_eq!(fill_prints(&library.inner, &|| false), PrintsPass::Through);
        assert_eq!(rows(), 1);
        // Stopped before its first file, it says that too.
        other.execute("DELETE FROM prints", []).unwrap();
        assert_eq!(fill_prints(&library.inner, &|| true), PrintsPass::Stopped);
    }

    /// A reading counts once what was read is stored, for a change that came after
    /// the folder's last recorded scan began, and for as long as the file's entry is
    /// exactly as it was read.
    #[cfg(unix)]
    #[test]
    fn a_reading_counts_once_it_is_stored() {
        let path = Path::new("/m/a/song.flac");
        let at: EntryTime = (1_000, 5);
        let read = ReadAs::default();
        read.read(path, Some(at));
        assert!(!read.is_as_read(path, at), "not stored yet");
        read.stored(path, Some(900));
        assert!(read.is_as_read(path, at));
        assert!(!read.is_as_read(path, (1_000, 6)), "changed since");
        assert!(!read.is_as_read(Path::new("/m/a/other.flac"), at));
        // Stored with nothing read before (a row made otherwise): nothing is known.
        read.stored(Path::new("/m/a/other.flac"), Some(900));
        assert!(!read.is_as_read(Path::new("/m/a/other.flac"), at));

        // A change the last recorded scan had before it, a folder never recorded, a
        // disk that keeps whole seconds: nothing to remember.
        for (since, at) in [
            (Some(1_000), (1_000, 5)),
            (None, (1_000, 5)),
            (Some(900), (1_000, 0)),
        ] {
            let read = ReadAs::default();
            read.read(path, Some(at));
            read.stored(path, since);
            assert!(!read.is_as_read(path, at), "{since:?} {at:?}");
        }

        // A scan recorded since makes it needless, for its own folder.
        read.forget_until(Path::new("/elsewhere"), 2_000);
        read.forget_until(Path::new("/m"), 999);
        assert!(read.is_as_read(path, at));
        read.forget_until(Path::new("/m"), 1_000);
        assert!(!read.is_as_read(path, at));
    }

    #[test]
    fn hidden_names() {
        assert!(is_hidden(std::ffi::OsStr::new(".DS_Store")));
        assert!(is_hidden(std::ffi::OsStr::new("._track.mp3")));
        assert!(!is_hidden(std::ffi::OsStr::new("track.mp3")));
    }

    /// A music folder is removed while it is scanned: from the moment the folder is
    /// gone from the library until its scan has been told to stop, nobody else gets
    /// the database. A batch of that scan written in between found the folder gone
    /// and its scan not cancelled, and went in as files opened by themselves: songs
    /// of the folder that stayed when the folder went.
    #[test]
    fn a_folder_that_goes_takes_the_database_until_its_scan_is_told_to_stop() {
        use crate::library::{Library, LibraryPaths};
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        crate::library::tests::write_wav(&music.join("a.wav"));
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        let root_id = library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(Duration::from_secs(30)));

        // A scan of the folder is running, as far as the queue knows, and the queue
        // is held: the removal cannot get as far as telling that scan to stop.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut queue = lock(&library.inner.scan.state);
        queue.current = Some((Some(root_id), Arc::clone(&cancel)));
        let removal = {
            let library = Arc::clone(&library);
            std::thread::spawn(move || library.remove_folder(root_id))
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while lock(&library.inner.state).root(root_id).is_some() {
            assert!(Instant::now() < deadline, "the folder did not go");
            std::thread::sleep(Duration::from_millis(5));
        }
        // (Time for the removal to let go of the database, if it does.)
        std::thread::sleep(Duration::from_millis(200));
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(
            library.inner.db.try_lock().is_err(),
            "the database is free while the folder's scan has not been told to stop"
        );
        drop(queue);
        removal.join().unwrap().unwrap();
        assert!(cancel.load(Ordering::Relaxed), "the scan was told to stop");
        assert!(library.snapshot().is_empty());
        lock(&library.inner.scan.state).current = None;
    }
    /// A library over a music folder with the given files, scanned, and what a scan
    /// of the whole folder knows of it when it begins.
    fn scanned_folder(names: &[&str]) -> ScannedFolder {
        scanned_folder_of(names, false)
    }

    type ScannedFolder = (
        tempfile::TempDir,
        Arc<crate::library::Library>,
        i64,
        PathBuf,
        HashMap<PathBuf, Known>,
    );

    /// [`scanned_folder`], with files that are copies of one another (`alike`) or
    /// each of another size (files alike in everything are taken for copies of one
    /// another, which is not what most of these tests are about).
    fn scanned_folder_of(names: &[&str], alike: bool) -> ScannedFolder {
        use crate::library::{Library, LibraryPaths};
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir_all(&music).unwrap();
        for (nth, name) in names.iter().enumerate() {
            let path = music.join(name);
            crate::library::tests::write_wav(&path);
            if !alike {
                let mut bytes = fs::read(&path).unwrap();
                bytes.resize(bytes.len() + 16 * nth, 0);
                fs::write(&path, bytes).unwrap();
            }
        }
        let (library, _) = Library::open(LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        let root_id = library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        assert_eq!(library.snapshot().len(), names.len());
        let known = lock(&library.inner.state)
            .tracks
            .values()
            .map(|entry| {
                let t = &entry.track;
                (
                    t.path.clone(),
                    Known {
                        id: t.id,
                        size: t.file_size,
                        mtime_ns: t.mtime_ns,
                        needs_touch: false,
                        reread: false,
                        art_id: None,
                        folder_art: false,
                    },
                )
            })
            .collect();
        (dir, library, root_id, music, known)
    }

    /// A drive that goes while its folder is walked leaves a walk that saw some of the
    /// known files and then nothing (the mount point stays, empty; what it lists from
    /// then on is "not there"). What the walk saw shows that the folder is the one
    /// known only while it is still there when the scan concludes: with every file
    /// gone by then, the songs the walk had not come to are kept, the folder is in
    /// doubt, and the scan is not recorded. (The files seen earlier were taken for
    /// proof, and every song not yet listed left the library.)
    #[test]
    fn what_a_walk_saw_shows_nothing_once_it_is_gone() {
        let (_dir, library, root_id, music, known) = scanned_folder(&["a.wav", "b.wav"]);
        let inner = &library.inner;
        let recorded = lock(&inner.state).root(root_id).unwrap().last_scan_at;
        let newest = known.values().map(|k| k.id).max().unwrap();
        let (a, b) = (music.join("a.wav"), music.join("b.wav"));
        // The walk came to `a`, and the drive went before it came to `b`.
        let walk = WalkResult {
            encountered: HashSet::from([a.clone()]),
            finished: true,
            ..WalkResult::default()
        };
        fs::remove_file(&a).unwrap();
        fs::remove_file(&b).unwrap();
        let cancel = AtomicBool::new(false);
        let shown = finish_scan(
            inner,
            root_id,
            &music,
            true,
            &known,
            &walk,
            &Came::default(),
            newest,
            true,
            unix_now() + 5,
            &cancel,
        );
        assert!(!shown, "nothing shows that this is the folder known");
        let state = lock(&inner.state);
        assert_eq!(state.tracks.len(), 2, "no song left the library");
        let b = &state.tracks[&known[&b].id].track;
        assert!(!b.available, "what is not there is away with its drive");
        let root = state.root(root_id).unwrap();
        assert_eq!(
            root.unconfirmed_after,
            Some(newest),
            "the folder is in doubt"
        );
        assert_eq!(root.last_scan_at, recorded, "and the scan is not recorded");
    }

    /// Nor does a song that the walk had not come to go into a copy of it that the
    /// walk did meet, when that copy's file is gone as well by the time the scan
    /// concludes (both lay on the drive that went): a file that is not there takes
    /// nothing over. Whether the copy came into the library a moment ago or long ago.
    /// (The song was handed to its copy, and its own row left the library.)
    #[test]
    fn a_copy_that_is_gone_as_well_takes_nothing_over() {
        for long_known in [false, true] {
            let (_dir, library, root_id, music, known) =
                scanned_folder_of(&["a.wav", "b.wav"], true);
            let inner = &library.inner;
            if long_known {
                lock(&inner.recently_added).clear();
            }
            let newest = known.values().map(|k| k.id).max().unwrap();
            let (a, b) = (music.join("a.wav"), music.join("b.wav"));
            let walk = WalkResult {
                encountered: HashSet::from([a.clone()]),
                finished: true,
                ..WalkResult::default()
            };
            fs::remove_file(&a).unwrap();
            fs::remove_file(&b).unwrap();
            let cancel = AtomicBool::new(false);
            finish_scan(
                inner,
                root_id,
                &music,
                true,
                &known,
                &walk,
                &Came::default(),
                newest,
                true,
                unix_now(),
                &cancel,
            );
            let state = lock(&inner.state);
            for path in [&a, &b] {
                let id = known[path].id;
                let track = state.tracks.get(&id).map(|entry| &entry.track);
                assert_eq!(
                    track.map(|t| &t.path),
                    Some(path),
                    "each song is in the library as it was (long known: {long_known})"
                );
            }
        }
    }

    /// The same for what else a walk goes by: a file whose song the listener removed
    /// from the library, met where it was, shows that the folder is the one known
    /// only while it is still there. With the drive gone since, the list of removed
    /// songs is not gone through (those of the drive would be forgotten, and be back
    /// as new songs with the drive).
    #[test]
    fn a_removed_songs_file_shows_nothing_once_it_is_gone() {
        let (_dir, library, root_id, music, mut known) = scanned_folder(&["a.wav", "r.wav"]);
        let inner = &library.inner;
        let (a, r) = (music.join("a.wav"), music.join("r.wav"));
        library.remove_tracks(&[known[&r].id]).unwrap();
        known.remove(&r);
        assert!(inner.is_removed(&r));
        let newest = known[&a].id;
        let mut walk = WalkResult {
            encountered: HashSet::from([a.clone()]),
            finished: true,
            ..WalkResult::default()
        };
        walk.met_removed(&r);
        let cancel = AtomicBool::new(false);
        let finish = |walk: &WalkResult| {
            finish_scan(
                inner,
                root_id,
                &music,
                true,
                &known,
                walk,
                &Came::default(),
                newest,
                true,
                unix_now(),
                &cancel,
            )
        };
        assert!(finish(&walk), "with the files there, the folder is known");
        fs::remove_file(&a).unwrap();
        fs::remove_file(&r).unwrap();
        assert!(!finish(&walk), "with them gone, nothing shows it");
    }

    #[test]
    fn directories_inside_others_are_left_out_and_paths_are_found_in_them() {
        let dirs: BTreeSet<PathBuf> = ["/m/a", "/m/a/b", "/m/ab", "/m/c/d", "/m/c/d/e/f", "/m/c"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let pruned = prune_nested(dirs);
        assert_eq!(
            pruned,
            ["/m/a", "/m/ab", "/m/c"].map(PathBuf::from).to_vec()
        );
        let set: HashSet<&Path> = pruned.iter().map(PathBuf::as_path).collect();
        for (path, inside) in [
            ("/m/a/song.flac", true),
            ("/m/a", true),
            ("/m/a/b/c/song.flac", true),
            ("/m/abc/song.flac", false),
            ("/m/song.flac", false),
            ("/m/c/sheet.cue/3", true),
        ] {
            assert_eq!(lies_in(Path::new(path), &set), inside, "{path}");
            // (What the comparison with every directory said.)
            assert_eq!(
                pruned.iter().any(|dir| Path::new(path).starts_with(dir)),
                inside,
                "{path}"
            );
        }
    }
}
