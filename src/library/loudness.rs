//! Volume leveling for files without ReplayGain tags: the app measures their loudness
//! itself (see `audio::loudness`) and keeps the result in its own database. The files
//! are only read, never written.
//!
//! One run, started by the user, goes through the albums that have something to
//! measure. An album none of whose tracks is tagged is measured as a whole, so that
//! album mode keeps the level differences between its tracks; its results are stored
//! together or not at all. Tracks of albums that are partly tagged, and of "albums"
//! too large to be one (a folder of loose files), are measured one by one.
use super::{Inner, State, lock};
use crate::audio::loudness::{Measurement, gain_db, integrated, measure_file};
use crate::audio::{PlaybackError, PlaybackErrorKind};
use crate::model::{ReplayGainTags, Track, TrackId};
use crate::storage::db::{Db, StoredTrack};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Albums with more tracks than this are not measured as one programme.
const ALBUM_TRACK_LIMIT: usize = 200;
/// Files measured at the same time, at most (playback must not be starved).
const MAX_WORKERS: usize = 4;

/// Progress of the measuring run, for the settings window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoudnessStatus {
    pub running: bool,
    /// Tracks the current (or last) run set out to measure.
    pub total: u64,
    /// Tracks of that run that have been dealt with.
    pub done: u64,
    /// Tracks of that run that could not be decoded.
    pub failed: u64,
}

#[derive(Default)]
pub(crate) struct LoudnessJob {
    running: AtomicBool,
    cancel: AtomicBool,
    total: AtomicU64,
    done: AtomicU64,
    failed: AtomicU64,
}

impl LoudnessJob {
    pub(crate) fn status(&self) -> LoudnessStatus {
        LoudnessStatus {
            running: self.running.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
            done: self.done.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Claims the job. False if a run is in progress already.
    pub(crate) fn begin(&self) -> bool {
        if self.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.failed.store(0, Ordering::Relaxed);
        true
    }
}

/// One file to measure, as it was when the run was planned.
#[derive(Debug, Clone, PartialEq)]
struct Job {
    id: TrackId,
    path: PathBuf,
    mtime_ns: i64,
    file_size: u64,
}

/// Files whose results are stored together.
#[derive(Debug, PartialEq)]
struct Group {
    /// The jobs are all the tracks of an album: it gets album values too.
    album: bool,
    /// The album the jobs' tracks were on when the run was planned.
    album_key: u64,
    jobs: Vec<Job>,
}

/// What a planned track looks like to the planner.
struct Candidate {
    job: Job,
    album_key: u64,
    available: bool,
    /// The file's tags give the track's gain: there is nothing to measure for it.
    tagged: bool,
    /// The file's tags give the album's gain, with or without the track's: the album
    /// has a value that was not measured here, and is not measured as a whole.
    album_tagged: bool,
    measured: bool,
}

/// Decides what to measure and what belongs together. `tracks` in library order.
fn plan(tracks: impl Iterator<Item = Candidate>) -> Vec<Group> {
    let mut order: Vec<u64> = Vec::new();
    let mut albums: HashMap<u64, Vec<Candidate>> = HashMap::new();
    for track in tracks {
        albums
            .entry(track.album_key)
            .or_insert_with(|| {
                order.push(track.album_key);
                Vec::new()
            })
            .push(track);
    }
    let mut groups = Vec::new();
    for key in order {
        let Some(tracks) = albums.remove(&key) else {
            continue;
        };
        // The songs `songs_to_measure` counts as waiting, and no others: what the
        // settings say is waiting is what a run measures.
        let wanting = |t: &Candidate| t.available && !t.tagged && !t.measured;
        if !tracks.iter().any(wanting) {
            continue;
        }
        let untagged = tracks.iter().all(|t| !t.tagged && !t.album_tagged);
        if untagged && tracks.len() <= ALBUM_TRACK_LIMIT {
            // The whole album again, also the tracks measured before: a track that
            // joined the album changes what the album as a whole reads.
            let whole = tracks.iter().all(|t| t.available);
            let jobs: Vec<Job> = tracks
                .into_iter()
                .filter(|t| t.available)
                .map(|t| t.job)
                .collect();
            if whole {
                groups.push(Group {
                    album: true,
                    album_key: key,
                    jobs,
                });
            } else {
                groups.extend(jobs.into_iter().map(|job| Group {
                    album: false,
                    album_key: key,
                    jobs: vec![job],
                }));
            }
        } else {
            groups.extend(tracks.into_iter().filter(wanting).map(|t| Group {
                album: false,
                album_key: key,
                jobs: vec![t.job],
            }));
        }
    }
    groups
}

/// The albums that have something measured but no one value for the album as a whole
/// (a correction put a song on another album: see [`forget_albums`]), and that can be
/// measured as one: by key, with how many of their songs were measured. An album that
/// cannot have a value (a file that cannot be read, tags that give some of the gains) is
/// not among them, or every run would measure it again.
fn albums_to_measure_again(tracks: &[Arc<Track>]) -> HashMap<u64, usize> {
    let mut gains: HashMap<u64, Option<f32>> = HashMap::new();
    let mut again: HashMap<u64, (usize, usize)> = HashMap::new();
    for track in tracks {
        if let Some(measured) = track.measured {
            let gain = measured.album_gain_db;
            let first = *gains.entry(track.album_key).or_insert(gain);
            if gain.is_none() || gain != first {
                again.insert(track.album_key, (0, 0));
            }
        }
    }
    if again.is_empty() {
        return HashMap::new();
    }
    for track in tracks {
        let Some((songs, measured)) = again.get_mut(&track.album_key) else {
            continue;
        };
        let tags = &track.replaygain;
        if !track.available
            || track.unmeasurable
            || tags.track_gain_db.is_some()
            || tags.album_gain_db.is_some()
        {
            again.remove(&track.album_key);
            continue;
        }
        *songs += 1;
        *measured += usize::from(track.measured.is_some());
    }
    again
        .into_iter()
        .filter(|(_, (songs, _))| *songs <= ALBUM_TRACK_LIMIT)
        .map(|(key, (_, measured))| (key, measured))
        .collect()
}

/// How many of these songs (the library's) a measuring run would find to measure: those
/// that were not measured yet, and those of albums that are to be measured again.
pub fn songs_to_measure(tracks: &[Arc<Track>]) -> usize {
    let new = tracks
        .iter()
        .filter(|track| track.available && track.wants_measuring())
        .count();
    new + albums_to_measure_again(tracks).values().sum::<usize>()
}

/// Lets go of what the albums `keys` were measured to be as a whole: other songs are on
/// them than were (a correction put a song on another album), and their songs would play
/// at the levels of two albums. What was measured of each song stays. The next run
/// measures these albums again (see [`albums_to_measure_again`]).
///
/// The caller holds the database and not the state, which is not held while the
/// database is written to: the player and the window look songs up in it.
pub(super) fn forget_albums(db: &mut Db, state: &Mutex<State>, keys: &HashSet<u64>) {
    if keys.is_empty() {
        return;
    }
    let ids: Vec<TrackId> = lock(state)
        .tracks
        .values()
        .map(|entry| &entry.track)
        .filter(|track| {
            keys.contains(&track.album_key)
                && track.measured.is_some_and(|m| m.album_gain_db.is_some())
        })
        .map(|track| track.id)
        .collect();
    if let Err(err) = db.forget_album_loudness(&ids) {
        tracing::warn!(%err, "could not let go of the measured loudness of changed albums");
        return;
    }
    let mut state = lock(state);
    for id in ids {
        state.update(id, |track| {
            if let Some(measured) = track.measured.as_mut() {
                (measured.album_gain_db, measured.album_peak) = (None, None);
            }
        });
    }
}

/// Puts a row in the library's memory that another one was taken into, or that was given
/// back what it had before that. What was corrected of the other song may have come or
/// gone with it, and put the song on another album: both albums are added to `albums`,
/// for [`forget_albums`] once all such rows are in.
pub(super) fn insert_merged(state: &mut State, row: StoredTrack, albums: &mut HashSet<u64>) -> u64 {
    let id = row.track.id;
    let before = state.tracks.get(&id).map(|entry| entry.track.album_key);
    let now = state.insert_stored(row).album_key;
    if let Some(before) = before
        && before != now
    {
        albums.extend([before, now]);
    }
    now
}

/// The values to store for a group from what was measured (`None` = could not be).
fn values_of(album: bool, measured: &[Option<Measurement>]) -> Vec<Option<ReplayGainTags>> {
    let complete: Option<Vec<Measurement>> = if album {
        measured.iter().cloned().collect()
    } else {
        None
    };
    let (album_gain_db, album_peak) = match &complete {
        Some(all) => (
            Some(gain_db(integrated(all))),
            Some(all.iter().fold(0f32, |peak, m| peak.max(m.peak))),
        ),
        None => (None, None),
    };
    measured
        .iter()
        .map(|m| {
            m.as_ref().map(|m| ReplayGainTags {
                track_gain_db: Some(gain_db(m.loudness())),
                track_peak: Some(m.peak),
                album_gain_db,
                album_peak,
            })
        })
        .collect()
}

impl Inner {
    /// [`forget_albums`], for a caller that holds neither lock.
    pub(super) fn forget_albums(&self, keys: &HashSet<u64>) {
        if !keys.is_empty() {
            forget_albums(&mut lock(&self.db), &self.state, keys);
        }
    }

    /// Stores the results of a group and shows them. A track whose file changed since
    /// the run was planned (or that is gone) is left out. Where one is on another album
    /// by now (it was corrected meanwhile), what was measured of the album as a whole is
    /// of none that there is: the songs get their own values only.
    fn commit_loudness(&self, group: &Group, values: Vec<Option<ReplayGainTags>>) {
        let jobs = &group.jobs;
        let stored: Vec<TrackId> = {
            let mut db = lock(&self.db);
            let rows: Vec<(TrackId, i64, u64, ReplayGainTags)> = {
                let state = lock(&self.state);
                let regrouped = jobs.iter().any(|job| {
                    let now = state.tracks.get(&job.id).map(|entry| entry.track.album_key);
                    now.is_some_and(|key| key != group.album_key)
                });
                jobs.iter()
                    .zip(values)
                    .filter_map(|(job, values)| {
                        let current = &state.tracks.get(&job.id)?.track;
                        let mut values = values?;
                        if regrouped {
                            (values.album_gain_db, values.album_peak) = (None, None);
                        }
                        (current.mtime_ns == job.mtime_ns && current.file_size == job.file_size)
                            .then_some((job.id, job.mtime_ns, job.file_size, values))
                    })
                    .collect()
            };
            if let Err(err) = db.set_loudness(&rows) {
                tracing::warn!(%err, "could not store measured loudness");
                return;
            }
            let mut state = lock(&self.state);
            rows.iter()
                .map(|(id, _, _, values)| {
                    state.update(*id, |t| t.measured = Some(*values));
                    *id
                })
                .collect()
        };
        self.publish_patch(&stored);
    }

    /// Remembers that `job`'s file, as it is, could not be read for measuring.
    ///
    /// Only while the folder it lies in can be seen. Where that is gone too (a drive
    /// unplugged, a share that dropped out in the middle of a run), the failure says
    /// nothing about the file: remembered, every song of that drive that the run
    /// still came to would stay unmeasured until the app is started again.
    fn mark_unmeasurable(&self, job: &Job) {
        let folder_is_there = super::cue::backing_file(&job.path)
            .parent()
            .is_some_and(std::path::Path::is_dir);
        if !folder_is_there {
            return;
        }
        let marked = {
            let mut state = lock(&self.state);
            let same = state.tracks.get(&job.id).is_some_and(|e| {
                e.track.mtime_ns == job.mtime_ns && e.track.file_size == job.file_size
            });
            same && state.update(job.id, |t| t.unmeasurable = true).is_some()
        };
        if marked {
            self.publish_patch(&[job.id]);
        }
    }

    /// The measuring run. `self.loudness` has been claimed by the caller.
    pub(crate) fn run_loudness(&self) {
        let groups = {
            let snapshot = self.snapshot();
            let again = albums_to_measure_again(&snapshot.tracks);
            plan(snapshot.tracks.iter().map(|t| Candidate {
                job: Job {
                    id: t.id,
                    path: t.path.clone(),
                    mtime_ns: t.mtime_ns,
                    file_size: t.file_size,
                },
                album_key: t.album_key,
                available: t.available,
                // (A file with the album's gain alone still lacks its own, which is
                // what track mode levels by: it is measured like one without tags.)
                tagged: t.replaygain.track_gain_db.is_some(),
                album_tagged: t.replaygain.album_gain_db.is_some(),
                // One that could not be read (in this run of the app, as it is now) is
                // left alone like one that was measured: trying again would read it,
                // and its whole album with it, for nothing.
                measured: (t.measured.is_some() || t.unmeasurable)
                    && !again.contains_key(&t.album_key),
            }))
        };
        let work: Vec<(usize, usize)> = groups
            .iter()
            .enumerate()
            .flat_map(|(g, group)| (0..group.jobs.len()).map(move |j| (g, j)))
            .collect();
        let job = &self.loudness;
        job.total.store(work.len() as u64, Ordering::Relaxed);
        self.notify();
        tracing::info!(tracks = work.len(), "measuring loudness");

        // Per group: what has been measured so far, and how many are still to come.
        type Pending = (Vec<Option<Measurement>>, usize);
        let pending: Vec<Mutex<Pending>> = groups
            .iter()
            .map(|g| Mutex::new((vec![None; g.jobs.len()], g.jobs.len())))
            .collect();
        let next = AtomicUsize::new(0);
        let stop = || job.cancel.load(Ordering::Relaxed) || self.shutdown.load(Ordering::Relaxed);
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get() / 2)
            .clamp(1, MAX_WORKERS)
            .min(work.len().max(1));
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    while !stop() {
                        let Some(&(g, j)) = work.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        let group = &groups[g];
                        let path = &group.jobs[j].path;
                        let measured = match guarded(|| measure_file(path, &job.cancel)) {
                            Ok(Some(measurement)) => Some(measurement),
                            // Cancelled in the middle of the file: not a result.
                            Ok(None) => break,
                            Err(err) => {
                                tracing::debug!(track = group.jobs[j].id, %err, "not measured");
                                job.failed.fetch_add(1, Ordering::Relaxed);
                                self.mark_unmeasurable(&group.jobs[j]);
                                None
                            }
                        };
                        let finished = {
                            let mut slot = lock(&pending[g]);
                            slot.0[j] = measured;
                            slot.1 -= 1;
                            (slot.1 == 0).then(|| std::mem::take(&mut slot.0))
                        };
                        job.done.fetch_add(1, Ordering::Relaxed);
                        match finished {
                            Some(all) => {
                                self.commit_loudness(group, values_of(group.album, &all));
                            }
                            None => self.notify(),
                        }
                    }
                });
            }
        });
        tracing::info!(
            done = job.done.load(Ordering::Relaxed),
            failed = job.failed.load(Ordering::Relaxed),
            "measuring loudness ended"
        );
    }

    /// Forgets everything that was measured.
    pub(crate) fn forget_loudness(&self) {
        let cleared: Vec<TrackId> = {
            let db = lock(&self.db);
            if let Err(err) = db.clear_loudness() {
                tracing::warn!(%err, "could not clear measured loudness");
                return;
            }
            let mut state = lock(&self.state);
            let ids: Vec<TrackId> = state
                .tracks
                .values()
                .filter(|e| e.track.measured.is_some() || e.track.unmeasurable)
                .map(|e| e.track.id)
                .collect();
            // A clean slate: what could not be read is tried again too.
            for &id in &ids {
                state.update(id, |t| {
                    t.measured = None;
                    t.unmeasurable = false;
                });
            }
            ids
        };
        self.publish_patch(&cleared);
    }
}

/// Runs the job on a library thread and releases it afterwards, whatever happens.
pub(crate) fn start(inner: &Arc<Inner>) -> bool {
    if inner.shutdown.load(Ordering::Relaxed) || !inner.loudness.begin() {
        return false;
    }
    let started = inner.spawn("oneum-loudness", |inner| {
        struct Release<'a>(&'a Inner);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.loudness.running.store(false, Ordering::SeqCst);
                self.0.notify();
            }
        }
        let _release = Release(&inner);
        inner.run_loudness();
    });
    if !started {
        // No thread, so no run: the job is free again.
        inner.loudness.running.store(false, Ordering::SeqCst);
    }
    started
}

/// Runs a measurement so that a decoder that panics on a damaged file costs that file
/// only: the worker goes on, the file is counted as not measured, and its album is
/// still committed. (Playback and the scan guard their decoding the same way.)
pub(crate) fn guarded<T>(
    measure: impl FnOnce() -> Result<T, PlaybackError>,
) -> Result<T, PlaybackError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(measure)).unwrap_or_else(|_| {
        Err(PlaybackError {
            kind: PlaybackErrorKind::Corrupt,
            detail: "decoder panicked".into(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: TrackId, album_key: u64) -> Candidate {
        Candidate {
            job: Job {
                id,
                path: PathBuf::from(format!("/music/{id}.flac")),
                mtime_ns: 1,
                file_size: 1,
            },
            album_key,
            available: true,
            tagged: false,
            album_tagged: false,
            measured: false,
        }
    }

    fn ids(groups: &[Group]) -> Vec<(bool, Vec<TrackId>)> {
        groups
            .iter()
            .map(|g| (g.album, g.jobs.iter().map(|j| j.id).collect()))
            .collect()
    }

    #[test]
    fn untagged_albums_are_measured_as_a_whole() {
        let groups = plan([candidate(1, 10), candidate(2, 10), candidate(3, 20)].into_iter());
        assert_eq!(ids(&groups), [(true, vec![1, 2]), (true, vec![3])]);
    }

    /// A song is put on another album while the album it was on is being measured: what
    /// comes of it is no album's that there is, and each song gets its own value only.
    #[test]
    fn an_album_that_changed_while_it_was_measured_gets_no_value() {
        let dir = tempfile::tempdir().unwrap();
        let (library, _) = super::super::Library::open(super::super::LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        let inner = &library.inner;
        let rows: Vec<StoredTrack> = [1, 2]
            .map(|n| {
                let mut track = crate::model::test_track(n);
                track.root_id = None;
                StoredTrack {
                    track,
                    compilation: false,
                    art_from_folder: false,
                    correction: None,
                }
            })
            .into();
        let ids = lock(&inner.db).upsert_tracks(&rows).unwrap();
        for id in &ids {
            let row = lock(&inner.db).get_track(*id).unwrap().unwrap();
            lock(&inner.state).insert_stored(row);
        }
        let album_key = rows[0].track.album_key;
        let group = Group {
            album: true,
            album_key,
            jobs: ids
                .iter()
                .zip(&rows)
                .map(|(id, row)| Job {
                    id: *id,
                    path: row.track.path.clone(),
                    mtime_ns: row.track.mtime_ns,
                    file_size: row.track.file_size,
                })
                .collect(),
        };
        let values = || {
            let gains = ReplayGainTags {
                track_gain_db: Some(-3.0),
                track_peak: Some(0.5),
                album_gain_db: Some(-4.0),
                album_peak: Some(0.6),
            };
            vec![Some(gains); 2]
        };
        let album_gains = || {
            ids.iter()
                .map(|id| library.track(*id).unwrap().measured.unwrap())
                .map(|measured| (measured.track_gain_db, measured.album_gain_db))
                .collect::<Vec<_>>()
        };
        inner.commit_loudness(&group, values());
        assert_eq!(album_gains(), [(Some(-3.0), Some(-4.0)); 2]);
        lock(&inner.state).update(ids[1], |track| track.album_key = album_key + 1);
        inner.commit_loudness(&group, values());
        assert_eq!(album_gains(), [(Some(-3.0), None); 2]);
    }

    /// An album has one value for all its songs: where they have none or several (a
    /// correction made one album of songs of two), it is measured again as a whole, and
    /// only where that can give it one.
    #[test]
    fn an_album_without_one_value_of_its_own_is_measured_again() {
        let song = |id: TrackId, album_key: u64, album_gain_db: Option<f32>| {
            let mut track = crate::model::test_track(id);
            track.album_key = album_key;
            track.replaygain = ReplayGainTags::default();
            track.measured = Some(ReplayGainTags {
                track_gain_db: Some(-3.0),
                album_gain_db,
                ..ReplayGainTags::default()
            });
            track
        };
        let again = |tracks: &[Track]| {
            let tracks: Vec<Arc<Track>> = tracks.iter().cloned().map(Arc::new).collect();
            let mut found: Vec<(u64, usize)> =
                albums_to_measure_again(&tracks).into_iter().collect();
            found.sort_unstable();
            (found, songs_to_measure(&tracks))
        };
        // Measured as the albums they are: nothing to do.
        let whole = [song(1, 10, Some(-4.0)), song(2, 10, Some(-4.0))];
        assert_eq!(again(&whole), (vec![], 0));
        // Without a value, with one that not all of them have, with two.
        let mut lacking = [
            song(1, 10, None),
            song(2, 20, Some(-4.0)),
            song(3, 20, None),
            song(4, 30, Some(-4.0)),
            song(5, 30, Some(-5.0)),
        ];
        assert_eq!(again(&lacking), (vec![(10, 1), (20, 2), (30, 2)], 5));
        // Where one of them cannot be measured, is not there or is tagged, the album as
        // a whole gets no value: measuring it would never end.
        lacking[0].unmeasurable = true;
        lacking[1].available = false;
        lacking[3].replaygain.album_gain_db = Some(-6.0);
        assert_eq!(again(&lacking), (vec![], 0));
        // Nor does a folder of more loose files than an album has.
        let many: Vec<Track> = (0..=ALBUM_TRACK_LIMIT)
            .map(|n| song(n as TrackId, 10, None))
            .collect();
        assert_eq!(again(&many), (vec![], 0));
        assert_eq!(again(&many[1..]).1, ALBUM_TRACK_LIMIT);
    }

    #[test]
    fn what_is_tagged_or_measured_already_is_left_alone() {
        // A tagged album: nothing to do. A measured album: nothing to do.
        let mut tagged = candidate(1, 10);
        tagged.tagged = true;
        let mut measured = candidate(2, 20);
        measured.measured = true;
        assert!(plan([tagged, measured].into_iter()).is_empty());

        // An album that is partly tagged: only the untagged track, on its own.
        let mut tagged = candidate(1, 10);
        tagged.tagged = true;
        let groups = plan([tagged, candidate(2, 10)].into_iter());
        assert_eq!(ids(&groups), [(false, vec![2])]);

        // A track joined a measured album: the album is measured again as a whole.
        let mut measured = candidate(1, 10);
        measured.measured = true;
        let groups = plan([measured, candidate(2, 10)].into_iter());
        assert_eq!(ids(&groups), [(true, vec![1, 2])]);
    }

    /// Tags that give the album's gain and not the track's leave the track without
    /// a gain of its own: it is measured. Alone, and so are the others of its album:
    /// the album has a value from elsewhere, and one measured here beside it would
    /// set its tracks against each other by two measures.
    #[test]
    fn a_track_with_the_albums_gain_alone_is_measured_on_its_own() {
        let mut album_only = candidate(1, 10);
        album_only.album_tagged = true;
        let groups = plan([album_only, candidate(2, 10)].into_iter());
        assert_eq!(ids(&groups), [(false, vec![1]), (false, vec![2])]);
        // With a gain of its own as well there is nothing to measure for it.
        let mut whole = candidate(1, 10);
        (whole.tagged, whole.album_tagged) = (true, true);
        assert!(plan([whole].into_iter()).is_empty());
        // Measured once, it is left alone like any other.
        let mut done = candidate(1, 10);
        (done.album_tagged, done.measured) = (true, true);
        assert!(plan([done].into_iter()).is_empty());
    }

    #[test]
    fn an_album_with_a_missing_file_gets_no_album_values() {
        let mut offline = candidate(1, 10);
        offline.available = false;
        let groups = plan([offline, candidate(2, 10), candidate(3, 10)].into_iter());
        assert_eq!(ids(&groups), [(false, vec![2]), (false, vec![3])]);
        // Nothing but missing files: nothing to do.
        let mut offline = candidate(1, 10);
        offline.available = false;
        assert!(plan([offline].into_iter()).is_empty());
    }

    #[test]
    fn a_folder_of_loose_files_is_not_an_album() {
        let many = (0..=ALBUM_TRACK_LIMIT as i64).map(|i| candidate(i, 10));
        let groups = plan(many);
        assert_eq!(groups.len(), ALBUM_TRACK_LIMIT + 1);
        assert!(groups.iter().all(|g| !g.album && g.jobs.len() == 1));
    }

    #[test]
    fn album_values_need_every_track() {
        let loud = Measurement {
            blocks: vec![0.1; 50],
            peak: 0.9,
        };
        let soft = Measurement {
            blocks: vec![0.025; 50],
            peak: 0.4,
        };
        let values = values_of(true, &[Some(loud.clone()), Some(soft.clone())]);
        let (a, b) = (values[0].expect("measured"), values[1].expect("measured"));
        assert_eq!(a.album_gain_db, b.album_gain_db);
        assert_eq!(a.album_peak, Some(0.9));
        assert_eq!(a.track_peak, Some(0.9));
        assert_eq!(b.track_peak, Some(0.4));
        // The soft track is 6 dB below the loud one; the album sits between them.
        let (ga, gb) = (
            a.track_gain_db.expect("gain"),
            b.track_gain_db.expect("gain"),
        );
        assert!((gb - ga - 6.02).abs() < 0.01, "{ga} {gb}");
        let album = a.album_gain_db.expect("album gain");
        assert!(album > ga && album < gb);

        // A track that could not be measured: the others get their own values only.
        let values = values_of(true, &[Some(loud.clone()), None]);
        assert_eq!(values[1], None);
        let only = values[0].expect("measured");
        assert_eq!(only.album_gain_db, None);
        assert_eq!(only.album_peak, None);
        assert_eq!(only.track_gain_db, a.track_gain_db);
        // Not an album: never album values.
        assert_eq!(
            values_of(false, &[Some(loud)])[0]
                .expect("measured")
                .album_gain_db,
            None
        );
    }

    #[test]
    fn a_decoder_that_panics_is_one_file_not_measured() {
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let outcome = guarded::<()>(|| panic!("index out of bounds in a decoder"));
        std::panic::set_hook(quiet);
        let error = outcome.expect_err("a failure, not a panic");
        assert_eq!(error.kind, PlaybackErrorKind::Corrupt);
        // What does not panic comes through as it is.
        assert_eq!(guarded(|| Ok(7)), Ok(7));
    }
}
