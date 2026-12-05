//! Connects the player to the library: track lookup, play counts, session persistence.
use crate::library::Library;
use crate::model::TrackId;
use crate::playback::{PlayableTrack, PlayerHost, QueueItem, QueueState, RepeatMode, Session};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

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
    resume: Mutex<HashMap<TrackId, u64>>,
}

struct Writer {
    jobs: Sender<Job>,
    thread: JoinHandle<()>,
}

enum Job {
    Play(TrackId),
    Listened(TrackId, u64),
    Resume(TrackId, Option<u64>),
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
        let resume = library.resume_points();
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

    /// The track a track is now: itself, or the one its row was taken into in this
    /// run (and is no longer there under its own id).
    fn as_it_is_now(&self, id: TrackId) -> TrackId {
        self.library.merged_into(id).unwrap_or(id)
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

/// What the writing thread keeps between jobs: a queue that could not be written
/// (written with the next save that comes, the queue's own or not) with what was to
/// be saved along with it (the order before shuffling is that queue's), and whether
/// the failure has been told already.
#[derive(Default)]
struct Pending {
    queue: Option<Vec<(u64, TrackId)>>,
    with_queue: Vec<(&'static str, String)>,
    failing: bool,
}

fn write_all(library: &Library, jobs: &std::sync::mpsc::Receiver<Job>) {
    let mut pending = Pending::default();
    while let Ok(job) = jobs.recv() {
        write_one(library, job, &mut pending);
    }
}

fn write_one(library: &Library, job: Job, pending: &mut Pending) {
    match job {
        Job::Play(id) => library.record_play(id),
        Job::Listened(id, ms) => library.record_listened(id, ms),
        Job::Resume(id, position) => library.set_resume_point(id, position),
        Job::Session { queue, values } => {
            if queue.is_some() {
                pending.queue = queue;
                pending.with_queue = values
                    .iter()
                    .filter(|(key, _)| *key != SESSION_KEY)
                    .cloned()
                    .collect();
            }
            // (A save of the position alone, after one of the queue that failed,
            // takes along what that one had: the queue is not written without it.)
            let kept = pending
                .with_queue
                .iter()
                .filter(|(key, _)| !values.iter().any(|(own, _)| own == key));
            let values: Vec<(&str, &str)> = values
                .iter()
                .chain(kept)
                .map(|(k, v)| (*k, v.as_str()))
                .collect();
            if library.save_session_quietly(pending.queue.as_deref(), &values) {
                pending.queue = None;
                pending.with_queue.clear();
                if std::mem::take(&mut pending.failing) {
                    tracing::info!("the playback session is saved again");
                }
            } else if !std::mem::replace(&mut pending.failing, true) {
                // (Told once: the player tries again every few seconds.)
                tracing::warn!("could not save the playback session: trying again with each save");
            }
        }
        Job::Flush(done) => {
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
        self.write(Job::Play(id));
    }

    fn record_listened(&self, id: TrackId, listened_ms: u64) {
        self.write(Job::Listened(id, listened_ms));
    }

    fn may_sound(&self) -> bool {
        crate::platform::sound::claim()
    }

    fn interruption_settled(&self, resumed: bool) {
        crate::platform::sound::interruption_settled(resumed);
    }

    fn resume_point(&self, id: TrackId) -> Option<u64> {
        let id = self.as_it_is_now(id);
        let resume = held(&self.resume);
        // (The places were read once: one of a track that was taken into this one
        // since, as the database has handed it over, is still under that track.)
        resume.get(&id).copied().or_else(|| {
            resume
                .iter()
                .find(|(was, _)| self.library.merged_into(**was) == Some(id))
                .map(|(_, at)| *at)
        })
    }

    fn set_resume_point(&self, id: TrackId, position_ms: Option<u64>) {
        // (The player names a song by the id it began to play it under: where its row
        // was taken into another since, the place is that one's, here as in the
        // database, which looks again as it writes.)
        let id = self.as_it_is_now(id);
        {
            let mut resume = held(&self.resume);
            resume.retain(|was, _| self.library.merged_into(*was) != Some(id));
            match position_ms {
                Some(ms) => resume.insert(id, ms),
                None => resume.remove(&id),
            };
        }
        self.write(Job::Resume(id, position_ms));
    }

    fn radio_picks(&self, seed: TrackId, exclude: &[TrackId], count: usize) -> Vec<TrackId> {
        self.library.radio_picks(seed, exclude, count)
    }

    fn load_session(&self) -> Option<Session> {
        // (What was saved last is read: written first, where it is still on its way.)
        self.flush();
        let meta = SessionMeta::read(&self.library.kv_get(SESSION_KEY)?);
        let items: Vec<QueueItem> = self
            .library
            .load_queue()
            .into_iter()
            .map(|(id, track)| QueueItem { id, track })
            .collect();
        let current = meta
            .current_item
            .and_then(|id| items.iter().position(|item| item.id == id))
            .or(meta.current);
        let unshuffled = match self.library.kv_get(SHUFFLE_ORDER_KEY) {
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
            position_ms: meta.position_ms,
            volume: meta.volume.unwrap_or(0.8),
        })
    }

    fn save_session(&self, session: &Session, queue_changed: bool) -> bool {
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
        let library = Library::open(paths).unwrap().0;
        let host = Arc::new(LibraryHost::new(library.clone(), || {}));
        let held = library.hold_database();
        let (done, finished) = channel();
        let player = {
            let host = host.clone();
            std::thread::spawn(move || {
                host.set_resume_point(7, Some(90_000));
                let known = host.resume_point(7);
                host.record_play(7);
                let saved = host.save_session(&session(&[7, 8], 1_000), true);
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
        assert_eq!(
            loaded.queue.items.len(),
            0,
            "(tracks 7 and 8 are not in this library)"
        );
    }
}
