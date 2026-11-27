//! Connects the player to the library: track lookup, play counts, session persistence.
use crate::library::Library;
use crate::model::TrackId;
use crate::playback::{PlayableTrack, PlayerHost, QueueItem, QueueState, RepeatMode, Session};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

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

pub struct LibraryHost {
    library: Arc<Library>,
    on_change: Box<dyn Fn() + Send + Sync>,
}

impl LibraryHost {
    pub fn new(library: Arc<Library>, on_change: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            library,
            on_change: Box::new(on_change),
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

    fn rating_of(&self, id: TrackId) -> u8 {
        self.library.track(id).map_or(0, |track| track.rating)
    }

    fn album_of(&self, id: TrackId) -> Option<u64> {
        // As the library shows albums: shuffling by album keeps a merged one whole.
        let key = self.library.track(id)?.album_key;
        Some(self.library.snapshot().shown_album_key(key))
    }

    fn record_play(&self, id: TrackId) {
        self.library.record_play(id);
    }

    fn record_listened(&self, id: TrackId, listened_ms: u64) {
        self.library.record_listened(id, listened_ms);
    }

    fn may_sound(&self) -> bool {
        crate::platform::sound::claim()
    }

    fn interruption_settled(&self, resumed: bool) {
        crate::platform::sound::interruption_settled(resumed);
    }

    fn resume_point(&self, id: TrackId) -> Option<u64> {
        self.library.resume_point(id)
    }

    fn set_resume_point(&self, id: TrackId, position_ms: Option<u64>) {
        self.library.set_resume_point(id, position_ms);
    }

    fn radio_picks(&self, seed: TrackId, exclude: &[TrackId], count: usize) -> Vec<TrackId> {
        self.library.radio_picks(seed, exclude, count)
    }

    fn load_session(&self) -> Option<Session> {
        let meta: SessionMeta = serde_json::from_str(&self.library.kv_get(SESSION_KEY)?).ok()?;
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
            // The queue and the rest go in together, or not at all.
            (Ok(json), Ok(order)) => {
                let mut values = vec![(SESSION_KEY, json.as_str())];
                if let Some(order) = &order {
                    values.push((SHUFFLE_ORDER_KEY, order.as_str()));
                }
                self.library.save_session(items.as_deref(), &values)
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
