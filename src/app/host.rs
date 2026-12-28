//! Connects the player to the library: track lookup, play counts, session persistence.
use crate::library::Library;
use crate::model::TrackId;
use crate::playback::{PlayableTrack, PlayerHost, QueueItem, QueueState, RepeatMode, Session};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long after something could not be written the writing thread tries again by
/// itself (see [`Pending`]).
const WRITE_RETRY: Duration = Duration::from_secs(2);
/// The most notes about songs that are kept while the database cannot be written (see
/// [`Pending`]): about a day of music, and next to no memory.
const NOTES_KEPT: usize = 1000;
/// How often the stored session is asked for at the start while the database does not
/// answer, and how long apart (see `LibraryHost::load_session`).
const READ_TRIES: u32 = 3;
const READ_RETRY: Duration = Duration::from_millis(300);

const SESSION_KEY: &str = "playback_session";
/// The order a shuffled queue had before it was shuffled: written with the queue,
/// not with each save of the position (it is as long as the queue).
const SHUFFLE_ORDER_KEY: &str = "playback_shuffle_order";

/// Everything of the session except the queue items, which live in their own table,
/// and the order before shuffling, which is written with them.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SessionMeta {
    current: Option<usize>,
    /// The current queue item by its id: the place (`current`) only where the id is
    /// not found (an entry before it may be gone when the queue is read again).
    current_item: Option<u64>,
    shuffle: bool,
    repeat: RepeatMode,
    /// Where an earlier version kept the order before shuffling (read, not written).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unshuffled: Vec<u64>,
    position_ms: u64,
    volume: Option<f32>,
}

impl SessionMeta {
    /// Read value by value: one this version does not read (written by another
    /// version: a type that changed, a repeat mode it does not know) is left at its
    /// default, and the rest is kept. Not read at all, the session would be taken as
    /// none, and the first save would write an empty queue over the stored one.
    fn read(json: &str) -> SessionMeta {
        let Ok(serde_json::Value::Object(values)) = serde_json::from_str(json) else {
            tracing::warn!("the saved playback session could not be read: its queue is kept");
            return SessionMeta::default();
        };
        fn value<T: serde::de::DeserializeOwned + Default>(
            values: &serde_json::Map<String, serde_json::Value>,
            name: &str,
        ) -> T {
            values
                .get(name)
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default()
        }
        SessionMeta {
            current: value(&values, "current"),
            current_item: value(&values, "current_item"),
            shuffle: value(&values, "shuffle"),
            repeat: value(&values, "repeat"),
            unshuffled: value(&values, "unshuffled"),
            position_ms: value(&values, "position_ms"),
            volume: value(&values, "volume"),
        }
    }
}

/// The stored session as it is read (see `LibraryHost::stored_session`).
type Stored = (SessionMeta, Vec<QueueItem>, Option<String>);

pub struct LibraryHost {
    library: Arc<Library>,
    on_change: Box<dyn Fn() + Send + Sync>,
    /// What the player writes (plays, places in long tracks, the session) is
    /// written by a thread of its own: the database may be held for long by a
    /// folder being removed or an import, and the player would wait with it (no next
    /// song, no seek, and after a while "the device does not answer").
    writer: Mutex<Option<Writer>>,
    /// The places remembered in long tracks, read once: asked for as a song starts,
    /// which must not wait for the database either.
    resume: Mutex<HashMap<TrackId, Place>>,
    /// The stored session could not be read at the start (the database did not
    /// answer), so the player began with nothing: its empty queue is not the
    /// listener's, and is not written over the stored one (see `save_session`).
    session_unread: AtomicBool,
}

struct Writer {
    jobs: Sender<Job>,
    thread: JoinHandle<()>,
}

/// A place left off in a track, and when it was saved (Unix seconds): where two
/// rows become one, the database keeps the place that was saved later, and so does
/// the host.
#[derive(Clone, Copy)]
struct Place {
    position_ms: u64,
    saved_at: i64,
}

/// What the player says of a song, to be written into the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    /// It counts as played, `at` that moment (Unix seconds): a play that is written
    /// late is still dated when it was heard.
    Play { track: TrackId, at: i64 },
    /// How long the play that was counted last for it was listened to.
    Listened { track: TrackId, ms: u64 },
    /// Where it was left off (`None`: nowhere any more), and when.
    Place {
        track: TrackId,
        position_ms: Option<u64>,
        at: i64,
    },
}

impl Note {
    fn write(self, library: &Library) -> Result<(), crate::library::LibraryError> {
        match self {
            Note::Play { track, at } => library.try_record_play(track, at),
            Note::Listened { track, ms } => library.try_record_listened(track, ms),
            Note::Place {
                track,
                position_ms,
                at,
            } => library.try_set_resume_point(track, position_ms, at),
        }
    }
}

enum Job {
    Note(Note),
    Session {
        queue: Option<Vec<(u64, TrackId)>>,
        values: Vec<(&'static str, String)>,
    },
    /// Says when everything before it has been written.
    Flush(Sender<()>),
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LibraryHost {
    pub fn new(library: Arc<Library>, on_change: impl Fn() + Send + Sync + 'static) -> Self {
        let resume = library
            .resume_points_dated()
            .into_iter()
            .map(|(track, (position_ms, saved_at))| {
                let place = Place {
                    position_ms,
                    saved_at,
                };
                (track, place)
            })
            .collect();
        let (jobs, received) = channel::<Job>();
        let writing = library.clone();
        let thread = std::thread::Builder::new()
            .name("oneum-player-writes".into())
            .spawn(move || write_all(&writing, &received))
            .ok();
        Self {
            library,
            on_change: Box::new(on_change),
            writer: Mutex::new(thread.map(|thread| Writer { jobs, thread })),
            resume: Mutex::new(resume),
            session_unread: AtomicBool::new(false),
        }
    }

    /// Writes `job` on the writing thread (or here, where there is none).
    fn write(&self, job: Job) {
        let job = match held(&self.writer).as_ref() {
            Some(writer) => match writer.jobs.send(job) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        write_one(&self.library, job, &mut Pending::default());
    }

    /// The places remembered, with those that came into the library since with library
    /// data (an import, a copy taken in): of two in one song the one saved later.
    fn places(&self) -> MutexGuard<'_, HashMap<TrackId, Place>> {
        let mut resume = held(&self.resume);
        for (id, position_ms, saved_at) in self.library.take_places_brought() {
            if resume.get(&id).is_none_or(|own| own.saved_at < saved_at) {
                let place = Place {
                    position_ms,
                    saved_at,
                };
                resume.insert(id, place);
            }
        }
        resume
    }

    /// The track a track is now: itself, or the one its row was taken into in this
    /// run (and is no longer there under its own id).
    fn as_it_is_now(&self, id: TrackId) -> TrackId {
        self.library.merged_into(id).unwrap_or(id)
    }

    /// The session as it is stored: what the player keeps beside the queue, the
    /// queue, and the order before shuffling where that has a value of its own.
    /// `Ok(None)`: none was ever saved. An error: the database could not be asked.
    fn stored_session(&self) -> Result<Option<Stored>, crate::library::LibraryError> {
        let Some(meta) = self.library.kv_read(SESSION_KEY)? else {
            return Ok(None);
        };
        let items = self
            .library
            .read_queue()?
            .into_iter()
            .map(|(id, track)| QueueItem { id, track })
            .collect();
        let order = self.library.kv_read(SHUFFLE_ORDER_KEY)?;
        Ok(Some((SessionMeta::read(&meta), items, order)))
    }

    /// Waits until what was handed to the writing thread has been written.
    pub fn flush(&self) {
        let (done, wait) = channel();
        self.write(Job::Flush(done));
        let _ = wait.recv();
    }
}

impl Drop for LibraryHost {
    /// What is still to be written is written before the host goes (the app's
    /// last save of the session, as it quits).
    fn drop(&mut self) {
        if let Some(writer) = held(&self.writer).take() {
            drop(writer.jobs);
            let _ = writer.thread.join();
        }
    }
}

/// What the writing thread has not written yet: of the session, and what was said of
/// songs. It is tried again with the next thing that comes to be written, and until
/// then every few seconds by the thread itself: the player is told that it is written
/// as soon as it is handed over (it must not wait for the database), so it does not
/// ask again, and a queue that was changed while nothing plays is followed by no other
/// save.
///
/// A save of the session that failed stays here whole: its queue, when it brought
/// one, and the latest of each of its values (the order before shuffling is that
/// queue's, and the queue is not written without it).
///
/// The notes are written in the order they came, each once and taken off the list as
/// it is written: one that is refused keeps those behind it waiting (how long a play
/// was listened to is told of the play before it), and not the ones before it, which
/// are in the library.
#[derive(Default)]
struct Pending {
    queue: Option<Vec<(u64, TrackId)>>,
    values: Vec<(&'static str, String)>,
    notes: VecDeque<Note>,
    /// Whether the failure has been told already (the session's, the notes').
    failing: bool,
    notes_failing: bool,
    /// When it is tried again, if nothing comes before.
    retry_at: Option<Instant>,
}

impl Pending {
    /// A save that came: what it brings takes the place of what was to be written.
    fn take_in(&mut self, queue: Option<Vec<(u64, TrackId)>>, values: Vec<(&'static str, String)>) {
        if queue.is_some() {
            self.queue = queue;
        }
        for (key, value) in values {
            match self.values.iter_mut().find(|(known, _)| *known == key) {
                Some(known) => known.1 = value,
                None => self.values.push((key, value)),
            }
        }
    }

    /// A note that came. One that says anew what the last of its kind about the song
    /// said (how long, where) takes its place: only the latest counts.
    fn take_note(&mut self, note: Note) {
        match note {
            Note::Play { .. } => {}
            Note::Listened { track, ms } => {
                // (Of the play it follows: one that was told of an earlier play stays.)
                let last = self.notes.iter_mut().rev().find(|known| {
                    matches!(known, Note::Play { track: of, .. } | Note::Listened { track: of, .. }
                        if *of == track)
                });
                if let Some(Note::Listened { ms: known, .. }) = last {
                    *known = ms;
                    return;
                }
            }
            Note::Place { track, .. } => self
                .notes
                .retain(|known| !matches!(known, Note::Place { track: of, .. } if *of == track)),
        }
        self.notes.push_back(note);
        // (The oldest goes. How long a play was listened to, when the play itself was
        // let go, finds none that it belongs to: see `Library::record_listened`.)
        if self.notes.len() > NOTES_KEPT {
            self.notes.pop_front();
        }
    }

    /// Writes what is still to be written.
    fn write(&mut self, library: &Library) {
        let session = self.write_session(library);
        let notes = self.write_notes(library);
        self.retry_at = (!session || !notes).then(|| Instant::now() + WRITE_RETRY);
    }

    /// Writes the notes, in their order, as far as they can be. Whether none is left.
    fn write_notes(&mut self, library: &Library) -> bool {
        while let Some(note) = self.notes.front() {
            if let Err(err) = note.write(library) {
                // (Told once, like the session's.)
                if !std::mem::replace(&mut self.notes_failing, true) {
                    tracing::warn!(%err, "could not note what was played: trying again");
                }
                return false;
            }
            self.notes.pop_front();
        }
        if std::mem::take(&mut self.notes_failing) {
            tracing::info!("what was played is noted again");
        }
        true
    }

    /// Writes what there is of the session, all of it together or none of it. Whether
    /// nothing of it is left.
    fn write_session(&mut self, library: &Library) -> bool {
        if self.queue.is_none() && self.values.is_empty() {
            return true;
        }
        let values: Vec<(&str, &str)> = self
            .values
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        if library.save_session_quietly(self.queue.as_deref(), &values) {
            self.queue = None;
            self.values.clear();
            if std::mem::take(&mut self.failing) {
                tracing::info!("the playback session is saved again");
            }
            true
        } else {
            // (Told once: it is tried again every few seconds, and with each save.)
            if !std::mem::replace(&mut self.failing, true) {
                tracing::warn!("could not save the playback session: trying again");
            }
            false
        }
    }
}

fn write_all(library: &Library, jobs: &std::sync::mpsc::Receiver<Job>) {
    let mut pending = Pending::default();
    loop {
        // (With something that could not be written: no longer than until it is tried
        // again.)
        let job = match pending.retry_at {
            None => match jobs.recv() {
                Ok(job) => job,
                Err(_) => break,
            },
            Some(at) => match jobs.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => {
                    pending.write(library);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        write_one(library, job, &mut pending);
    }
    // The app is quitting: what could not be written gets a last try.
    pending.write(library);
}

fn write_one(library: &Library, job: Job, pending: &mut Pending) {
    match job {
        Job::Note(note) => {
            pending.take_note(note);
            pending.write(library);
        }
        Job::Session { queue, values } => {
            pending.take_in(queue, values);
            pending.write(library);
        }
        Job::Flush(done) => {
            // (What could not be written before is tried now: whoever waits for what
            // was handed over waits for that too.)
            pending.write(library);
            let _ = done.send(());
        }
    }
}

impl PlayerHost for LibraryHost {
    fn track(&self, id: TrackId) -> Option<PlayableTrack> {
        self.library.track(id).map(|t| PlayableTrack {
            path: t.path.clone(),
            replaygain: t.leveling(),
            duration_ms: t.duration_ms,
            available: t.available,
            sample_rate: t.playback_rate(),
            bit_depth: t.bit_depth,
            album_key: t.album_key,
        })
    }

    fn has_track(&self, id: TrackId) -> bool {
        self.library.track(id).is_some()
    }

    fn merged_into(&self, id: TrackId) -> Option<TrackId> {
        self.library.merged_into(id)
    }

    fn rating_of(&self, id: TrackId) -> u8 {
        self.library.track(id).map_or(0, |track| track.rating)
    }

    fn album_of(&self, id: TrackId) -> Option<u64> {
        // As the library shows albums: shuffling by album keeps a merged one whole.
        let key = self.library.track(id)?.album_key;
        Some(self.library.snapshot().shown_album_key(key))
    }

    fn record_play(&self, id: TrackId) {
        self.write(Job::Note(Note::Play {
            track: id,
            at: crate::library::unix_now(),
        }));
    }

    fn record_listened(&self, id: TrackId, listened_ms: u64) {
        self.write(Job::Note(Note::Listened {
            track: id,
            ms: listened_ms,
        }));
    }

    fn may_sound(&self) -> bool {
        crate::platform::sound::claim()
    }

    fn interruption_settled(&self, resumed: bool) {
        crate::platform::sound::interruption_settled(resumed);
    }

    fn resume_point(&self, id: TrackId) -> Option<u64> {
        let id = self.as_it_is_now(id);
        let resume = self.places();
        // (The places were read once: one of a track that was taken into this one
        // since is still under that track here. The database has handed it over
        // unless the track's own was saved later, or at the same moment.)
        let own = resume.get(&id).copied();
        let handed = resume
            .iter()
            .filter(|(was, _)| **was != id && self.library.merged_into(**was) == Some(id))
            // (Of two saved at the same moment always the same one.)
            .max_by_key(|(was, place)| (place.saved_at, std::cmp::Reverse(**was)))
            .map(|(_, place)| *place);
        let place = match (own, handed) {
            (Some(own), Some(handed)) if handed.saved_at > own.saved_at => Some(handed),
            (Some(own), _) => Some(own),
            (None, handed) => handed,
        };
        place.map(|place| place.position_ms)
    }

    fn set_resume_point(&self, id: TrackId, position_ms: Option<u64>) {
        // (The player names a song by the id it began to play it under: where its row
        // was taken into another since, the place is that one's, here as in the
        // database, which looks again as it writes.)
        let id = self.as_it_is_now(id);
        let at = crate::library::unix_now();
        {
            let mut resume = self.places();
            resume.retain(|was, _| self.library.merged_into(*was) != Some(id));
            match position_ms {
                Some(position_ms) => {
                    let place = Place {
                        position_ms,
                        saved_at: at,
                    };
                    resume.insert(id, place)
                }
                None => resume.remove(&id),
            };
        }
        self.write(Job::Note(Note::Place {
            track: id,
            position_ms,
            at,
        }));
    }

    fn radio_picks(&self, seed: TrackId, exclude: &[TrackId], count: usize) -> Vec<TrackId> {
        self.library.radio_picks(seed, exclude, count)
    }

    fn load_session(&self) -> Option<Session> {
        // (What was saved last is read: written first, where it is still on its way.)
        self.flush();
        // A database that does not answer is asked a few times. If it still does not,
        // there is a session and it cannot be read, which is not "no session": the
        // player begins with nothing, and that nothing is not saved over it.
        let mut tries = 1;
        let stored = loop {
            match self.stored_session() {
                Err(_) if tries < READ_TRIES => {
                    tries += 1;
                    std::thread::sleep(READ_RETRY);
                }
                read => break read,
            }
        };
        let (meta, items, order) = match stored {
            Ok(Some(stored)) => stored,
            Ok(None) => {
                self.session_unread.store(false, Ordering::Relaxed);
                return None;
            }
            Err(err) => {
                tracing::warn!(%err, "the saved playback session could not be read: it is kept");
                self.session_unread.store(true, Ordering::Relaxed);
                return None;
            }
        };
        self.session_unread.store(false, Ordering::Relaxed);
        let found = meta
            .current_item
            .and_then(|id| items.iter().position(|item| item.id == id));
        // The song that was playing is no longer in the queue (its row went with its
        // track, and no save of the session followed). What stands at its place now
        // is the best guess at where to go on, but it is another song: it begins at
        // its beginning, not where that one was left off.
        let another_song = meta.current_item.is_some() && found.is_none();
        let current = found.or(meta.current);
        let unshuffled = match order {
            Some(order) => serde_json::from_str(&order).unwrap_or_default(),
            None if !meta.unshuffled.is_empty() => {
                // Written by an earlier version: from now on kept in its own place,
                // where the saves of the position leave it alone.
                if let Ok(order) = serde_json::to_string(&meta.unshuffled) {
                    self.library.kv_set(SHUFFLE_ORDER_KEY, &order);
                }
                meta.unshuffled
            }
            None => Vec::new(),
        };
        Some(Session {
            queue: QueueState {
                items,
                current,
                shuffle: meta.shuffle,
                repeat: meta.repeat,
                unshuffled,
            },
            position_ms: if another_song { 0 } else { meta.position_ms },
            volume: meta.volume.unwrap_or(0.8),
        })
    }

    /// Hands the session to the writing thread. True once it is handed over: the
    /// player must not wait for the database, and a session that cannot be written
    /// then is kept by that thread and tried again until it is (see [`Pending`]).
    fn save_session(&self, session: &Session, queue_changed: bool) -> bool {
        let mut queue_changed = queue_changed;
        if self.session_unread.load(Ordering::Relaxed) {
            if session.queue.items.is_empty() {
                // The stored session could not be read, so the player began with
                // nothing. Saved, that would be written over the listener's queue,
                // which is still there and is read at the next start.
                return true;
            }
            // A queue the listener made in this run is theirs: saved like any other,
            // whole, in the place of the one that could not be read.
            self.session_unread.store(false, Ordering::Relaxed);
            queue_changed = true;
        }
        let items: Option<Vec<(u64, TrackId)>> = queue_changed.then(|| {
            session
                .queue
                .items
                .iter()
                .map(|i| (i.id, i.track))
                .collect()
        });
        let queue = &session.queue;
        let meta = SessionMeta {
            current: queue.current,
            current_item: queue
                .current
                .and_then(|at| queue.items.get(at))
                .map(|item| item.id),
            shuffle: queue.shuffle,
            repeat: queue.repeat,
            unshuffled: Vec::new(),
            position_ms: session.position_ms,
            volume: Some(session.volume),
        };
        let order = queue_changed
            .then(|| serde_json::to_string(&queue.unshuffled))
            .transpose();
        match (serde_json::to_string(&meta), order) {
            // The queue and the rest go in together, or not at all; on the writing
            // thread, which keeps a queue it could not write until it can.
            (Ok(json), Ok(order)) => {
                let mut values = vec![(SESSION_KEY, json)];
                if let Some(order) = order {
                    values.push((SHUFFLE_ORDER_KEY, order));
                }
                self.write(Job::Session {
                    queue: items,
                    values,
                });
                true
            }
            (Err(err), _) | (_, Err(err)) => {
                tracing::warn!(%err, "could not encode the playback session");
                false
            }
        }
    }

    fn changed(&self) {
        (self.on_change)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LibraryPaths;
    use crate::playback::{QueueItem, QueueState};
    use std::time::Duration;

    fn session(tracks: &[TrackId], position_ms: u64) -> Session {
        Session {
            queue: QueueState {
                items: tracks
                    .iter()
                    .enumerate()
                    .map(|(at, &track)| QueueItem {
                        id: at as u64 + 1,
                        track,
                    })
                    .collect(),
                current: Some(0),
                shuffle: false,
                repeat: RepeatMode::Off,
                unshuffled: Vec::new(),
            },
            position_ms,
            volume: 0.5,
        }
    }

    /// While the database is held (a folder being removed, an import), what the
    /// player writes does not keep it waiting: the plays, the places in long tracks
    /// and the session are written when the database is free, in the order they
    /// came, and a place asked for is known at once.
    #[test]
    fn the_player_does_not_wait_for_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::create_dir_all(&paths.cache_dir).unwrap();
        // (Two songs that are in the library: a session is read back with the place
        // in its song only where that song is still in its queue.)
        let files = [dir.path().join("a.wav"), dir.path().join("b.wav")];
        for file in &files {
            write_wav(file);
        }
        let library = Library::open(paths).unwrap().0;
        let ids = library.import_files(&files);
        assert_eq!(ids.len(), 2);
        let host = Arc::new(LibraryHost::new(library.clone(), || {}));
        let held = library.hold_database();
        let (done, finished) = channel();
        let player = {
            let (host, ids) = (host.clone(), ids.clone());
            std::thread::spawn(move || {
                host.set_resume_point(ids[0], Some(90_000));
                let known = host.resume_point(ids[0]);
                host.record_play(ids[0]);
                let saved = host.save_session(&session(&ids, 1_000), true);
                let _ = done.send((known, saved));
            })
        };
        let answered = finished.recv_timeout(Duration::from_secs(3));
        drop(held);
        player.join().unwrap();
        let (known, saved) = answered.expect("the player went on while the database was held");
        assert_eq!(known, Some(90_000));
        assert!(saved);
        // Once free, all of it is there.
        let loaded = host.load_session().expect("the session was written");
        assert_eq!(loaded.position_ms, 1_000);
        assert_eq!(loaded.queue.items.len(), 2);
        assert_eq!(library.resume_point(ids[0]), Some(90_000));
        assert_eq!(library.track(ids[0]).unwrap().play_count, 1);
    }

    /// A place that came into the library with library data is known to the player at
    /// once, not at the next start; one that it left off later itself stays.
    #[test]
    fn a_place_that_came_with_library_data_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        let files = [dir.path().join("a.wav"), dir.path().join("b.wav")];
        for file in &files {
            write_wav(file);
        }
        let library = Library::open(paths).unwrap().0;
        let ids = library.import_files(&files);
        for id in &ids {
            library.try_set_resume_point(*id, Some(1), 2_000).unwrap();
        }
        let backup = library.back_up(3_000, &[]).unwrap();
        library.set_resume_point(ids[0], None);
        library.set_resume_point(ids[1], None);
        let host = LibraryHost::new(library.clone(), || {});
        assert_eq!(host.resume_point(ids[0]), None);
        host.set_resume_point(ids[1], Some(0));
        host.flush();
        library.bring_back(&backup).unwrap();
        assert_eq!(host.resume_point(ids[0]), Some(1));
        assert_eq!(host.resume_point(ids[1]), Some(0));
        // Heard to its end after that: it is not there again.
        host.set_resume_point(ids[0], None);
        assert_eq!(host.resume_point(ids[0]), None);
    }

    /// What is kept of songs while the database cannot be written: the latest of what
    /// is said anew (how long the last play was listened to, where a song was left
    /// off), every play, and no more than so many of all of it, the oldest let go.
    #[test]
    fn what_is_kept_of_songs_is_the_latest_and_not_without_end() {
        let mut pending = Pending::default();
        let play = |track, at| Note::Play { track, at };
        let listened = |track, ms| Note::Listened { track, ms };
        let place = |track, position_ms, at| Note::Place {
            track,
            position_ms,
            at,
        };
        for note in [
            // (Told of a play that is written already.)
            listened(1, 10),
            place(2, Some(5), 1),
            play(1, 100),
            listened(1, 20),
            listened(1, 30),
            play(3, 200),
            listened(1, 40),
            place(2, None, 2),
            play(1, 300),
            listened(1, 50),
        ] {
            pending.take_note(note);
        }
        assert_eq!(
            pending.notes,
            [
                listened(1, 10),
                play(1, 100),
                listened(1, 40),
                play(3, 200),
                place(2, None, 2),
                play(1, 300),
                listened(1, 50),
            ]
        );

        let more = NOTES_KEPT as i64 + 5;
        for at in 0..more {
            pending.take_note(play(9, at));
        }
        assert_eq!(pending.notes.len(), NOTES_KEPT);
        assert_eq!(pending.notes.front(), Some(&play(9, 5)));
        assert_eq!(pending.notes.back(), Some(&play(9, more - 1)));
    }

    /// Minimal 16-bit mono PCM WAV, a quarter of a second long.
    fn write_wav(path: &std::path::Path) {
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
        std::fs::write(path, bytes).unwrap();
    }
}
