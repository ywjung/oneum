//! Tracks of media servers on the network.
//!
//! They are not part of the library: a server is browsed as it presents itself, and
//! only what is put into the play queue is kept, so that the queue can name it and be
//! restored at the next start. Such a track has a negative id (the library's own are
//! positive), and its address travels where a file's path does ([`Track::path`]),
//! written as the `http://` address; `model::http_address` tells the two apart. Nothing
//! of the library's lists, search, statistics, favourites or playlists sees them.
use super::{Inner, Library, lock, unix_now};
use crate::model::{ReplayGainTags, Track, TrackId};
use crate::storage::db::RemoteRow;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// The largest cover taken from a server.
const MAX_COVER_BYTES: u64 = 16 << 20;
/// The most covers one adding of tracks sets out to fetch. A folder of thousands,
/// each track with a cover address of its own, would be thousands of requests for
/// songs that may never play; the next adding fetches the next ones.
const MAX_COVERS_AT_ONCE: usize = 500;

/// What browsing a server tells of one of its tracks.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteTrack {
    /// Where the audio is (`http://…`).
    pub url: String,
    /// The server's name.
    pub server: String,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub track_no: Option<u32>,
    pub genre: String,
    /// 0 when the server does not say.
    pub duration_ms: u64,
    /// The file's kind as the app names kinds ("flac", "mp3", …).
    pub container: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: Option<u8>,
    pub file_size: u64,
    pub art_url: Option<String>,
}

/// The servers' tracks that are kept (see the module).
#[derive(Default)]
pub(crate) struct Catalog {
    /// Replaced, not changed, on every change: the window takes a copy of the handle.
    tracks: Arc<HashMap<TrackId, Arc<Track>>>,
    by_url: HashMap<String, TrackId>,
    /// The server's name and the cover's address, by track.
    extra: HashMap<TrackId, (String, Option<String>)>,
    /// The covers that are being fetched, by address, with the tracks that wait for
    /// each: an address is asked for once, however often its tracks are added.
    fetching: HashMap<String, Vec<TrackId>>,
    /// The addresses of covers that are to be fetched again (their file left the
    /// cache and they were asked for, see [`Inner::refetch_remote_art`]), in the
    /// order they were asked for; each is in `fetching` too.
    asked_again: VecDeque<String>,
    /// A thread is fetching what is in `asked_again`: one at a time, however many
    /// covers the window asks for at once.
    asking_again: bool,
}

impl Catalog {
    /// What was kept by the last run. The saved queue names all of it: the rest was
    /// forgotten before this is read (see [`Library::open`]).
    pub(crate) fn from_rows(rows: Vec<RemoteRow>) -> Self {
        let mut catalog = Catalog::default();
        let mut tracks = HashMap::with_capacity(rows.len());
        for row in rows {
            let id = -row.id;
            catalog.by_url.insert(row.url.clone(), id);
            catalog
                .extra
                .insert(id, (row.server.clone(), row.art_url.clone()));
            tracks.insert(id, Arc::new(track_of(&row)));
        }
        catalog.tracks = Arc::new(tracks);
        catalog
    }

    pub(crate) fn art_ids(&self) -> impl Iterator<Item = &String> {
        self.tracks.values().filter_map(|t| t.art_id.as_ref())
    }
}

/// The track as the rest of the app knows tracks. What only a file in the library has
/// (a folder, tags read from the file, counts, measurements) is empty.
fn track_of(row: &RemoteRow) -> Track {
    let path = PathBuf::from(&row.url);
    Track {
        id: -row.id,
        root_id: None,
        available: true,
        title: row.title.clone(),
        artist: row.artist.clone(),
        album_artist: row.album_artist.clone(),
        album: row.album.clone(),
        // By its names alone (no folder): the same album of the same server is one.
        album_key: super::ident::album_key(&row.album, &row.album_artist, false, &path),
        disc_no: None,
        track_no: row.track_no,
        year: None,
        genre: row.genre.clone(),
        credits: None,
        duration_ms: row.duration_ms,
        codec: row.container.clone(),
        container: row.container.clone(),
        sample_rate: row.sample_rate,
        channels: row.channels,
        bit_depth: row.bit_depth,
        bitrate_kbps: None,
        file_size: row.file_size,
        mtime_ns: 0,
        replaygain: ReplayGainTags::default(),
        measured: None,
        unmeasurable: false,
        check: None,
        art_id: row.art_id.clone(),
        favorite: false,
        rating: 0,
        play_count: 0,
        last_played_at: None,
        added_at: row.added_at,
        path,
    }
}

impl Library {
    /// True for the id of a media server's track.
    pub fn is_remote(id: TrackId) -> bool {
        id < 0
    }

    /// Keeps tracks of a media server so that they can be queued, and returns the id
    /// of each, in their order: `None` for one that could not be kept (an address
    /// the app does not follow, a row the database did not take), so that the one
    /// at a place is the one that was given at that place. A track that is kept
    /// already keeps its id. Their covers are fetched in the background. Blocking
    /// (it writes to the database): not for a frame of the window.
    pub fn add_remote(self: &Arc<Self>, tracks: &[RemoteTrack]) -> Vec<Option<TrackId>> {
        let now = unix_now();
        let mut ids: Vec<Option<TrackId>> = vec![None; tracks.len()];
        let mut wanted_art: Vec<String> = Vec::new();
        {
            let db = lock(&self.inner.db);
            // One transaction for all of them: a folder is thousands of rows, each
            // of which would otherwise be written to the disk by itself. (Without
            // one, should it not begin, they are written one by one as before.)
            let batch = db.batch();
            let mut written: Vec<(usize, RemoteRow)> = Vec::with_capacity(tracks.len());
            for (place, track) in tracks.iter().enumerate() {
                if crate::model::http_address(std::path::Path::new(&track.url)).is_none() {
                    continue;
                }
                let mut row = RemoteRow {
                    id: 0,
                    url: track.url.clone(),
                    server: track.server.clone(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album_artist: track.album_artist.clone(),
                    album: track.album.clone(),
                    track_no: track.track_no,
                    genre: track.genre.clone(),
                    duration_ms: track.duration_ms,
                    container: track.container.clone(),
                    sample_rate: track.sample_rate,
                    channels: track.channels,
                    bit_depth: track.bit_depth,
                    file_size: track.file_size,
                    art_url: track.art_url.clone(),
                    art_id: None,
                    added_at: now,
                };
                match db.upsert_remote_track(&row) {
                    Ok(id) => row.id = id,
                    Err(err) => {
                        tracing::warn!(%err, "could not keep a server's track");
                        continue;
                    }
                }
                written.push((place, row));
            }
            // Only once the rows are in the database for good are they kept here and
            // told of. Where the transaction fails as it is finished, none of them
            // is in it, and the numbers it gave out are given out again, to other
            // tracks: an id told of now would name one of those later, in the queue.
            let in_database = match batch {
                Ok(batch) => match batch.commit() {
                    Ok(()) => true,
                    Err(err) => {
                        tracing::warn!(%err, "could not keep a server's tracks");
                        false
                    }
                },
                Err(_) => true,
            };
            let mut catalog = lock(&self.inner.remote);
            if !in_database {
                // (What was kept before is as it was, in the database and here.)
                for (place, row) in &written {
                    ids[*place] = catalog.by_url.get(&row.url).copied();
                }
                return ids;
            }
            let mut all = (*catalog.tracks).clone();
            // Which covers have their file in the cache (asked once for each).
            let mut there: HashMap<String, bool> = HashMap::new();
            for (place, mut row) in written {
                let id = -row.id;
                // A cover fetched before stays while the cover's address is the same.
                let known = catalog.extra.get(&id).map(|(_, art)| art.clone());
                if known.as_ref() == Some(&row.art_url) {
                    row.art_id = all.get(&id).and_then(|t| t.art_id.clone());
                }
                // Fetched is what has no cover yet, and what has one whose file is
                // no longer in the cache (the cache is the system's to clear, and
                // trimmed when it grows): that one is asked for again where it
                // came from.
                let in_cache = row.art_id.as_ref().is_some_and(|art| {
                    *there
                        .entry(art.clone())
                        .or_insert_with(|| self.inner.art.file_for(art).is_file())
                });
                if !in_cache && let Some(art) = &row.art_url {
                    match catalog.fetching.get_mut(art) {
                        Some(waiting) => waiting.push(id),
                        None if wanted_art.len() < MAX_COVERS_AT_ONCE => {
                            catalog.fetching.insert(art.clone(), vec![id]);
                            wanted_art.push(art.clone());
                        }
                        None => {}
                    }
                }
                catalog.by_url.insert(row.url.clone(), id);
                catalog
                    .extra
                    .insert(id, (row.server.clone(), row.art_url.clone()));
                all.insert(id, Arc::new(track_of(&row)));
                ids[place] = Some(id);
            }
            catalog.tracks = Arc::new(all);
        }
        self.inner.remote_generation.fetch_add(1, Ordering::Release);
        self.inner.notify();
        if !wanted_art.is_empty() {
            self.inner.fetch_remote_art(wanted_art);
        }
        ids
    }

    /// The servers' tracks that are kept. A new handle after every change (see
    /// [`Library::remote_generation`]).
    pub fn remote_tracks(&self) -> Arc<HashMap<TrackId, Arc<Track>>> {
        Arc::clone(&lock(&self.inner.remote).tracks)
    }

    /// Bumped whenever [`Library::remote_tracks`] gives something else.
    pub fn remote_generation(&self) -> u64 {
        self.inner.remote_generation.load(Ordering::Acquire)
    }

    /// The name of the server a kept track is on.
    pub fn remote_server(&self, id: TrackId) -> Option<String> {
        lock(&self.inner.remote)
            .extra
            .get(&id)
            .map(|(server, _)| server.clone())
    }

    pub(crate) fn remote_track(&self, id: TrackId) -> Option<Arc<Track>> {
        lock(&self.inner.remote).tracks.get(&id).cloned()
    }
}

impl Inner {
    /// Fetches covers from their server, one per address, and gives them to the
    /// tracks that asked. On a thread of its own: a server may be slow or gone.
    fn fetch_remote_art(self: &Arc<Self>, wanted: Vec<String>) {
        let inner = Arc::clone(self);
        let unasked = wanted.clone();
        let spawned = std::thread::Builder::new()
            .name("oneum-remote-art".into())
            .spawn(move || {
                for url in wanted {
                    if inner.shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    inner.fetch_remote_cover(&url);
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(%err, "could not start fetching covers");
            let mut catalog = lock(&self.remote);
            for url in unasked {
                catalog.fetching.remove(&url);
            }
        }
    }

    /// Fetches the cover at `url` and gives it to the tracks that wait for it (see
    /// `Catalog::fetching`). Blocking: on a thread that fetches covers.
    fn fetch_remote_cover(&self, url: &str) {
        let waiting =
            || -> Vec<TrackId> { lock(&self.remote).fetching.remove(url).unwrap_or_default() };
        // The tracks that wait may have their cover by now: a server names one
        // picture by an address per track, and the first of them brought it back.
        if self.waiting_have_their_cover(url) {
            waiting();
            return;
        }
        let limits = crate::net::http::Limits::new(MAX_COVER_BYTES);
        let art_id = match crate::net::http::get(url, &limits) {
            Ok(bytes) => self.art.store_embedded(&bytes),
            Err(err) => {
                tracing::debug!(%err, "no cover from the server");
                None
            }
        };
        // (Whoever asked for this cover while it was on its way, too.)
        let ids = waiting();
        if let Some(art_id) = art_id {
            // It is there (again): should its file go once more, it can be asked
            // for once more (see `ArtJobs::failed`).
            lock(&self.art_jobs).failed.remove(&art_id);
            self.set_remote_art(&ids, url, &art_id);
        }
    }

    /// Whether every track that waits for the cover at `url` has a cover whose file
    /// is in the cache. (Not so for a track that never had one.)
    fn waiting_have_their_cover(&self, url: &str) -> bool {
        let covers: Vec<Option<String>> = {
            let catalog = lock(&self.remote);
            catalog
                .fetching
                .get(url)
                .map(|ids| {
                    ids.iter()
                        .map(|id| catalog.tracks.get(id).and_then(|t| t.art_id.clone()))
                        .collect()
                })
                .unwrap_or_default()
        };
        !covers.is_empty()
            && covers.iter().all(|cover| {
                cover
                    .as_deref()
                    .is_some_and(|cover| self.art.file_for(cover).is_file())
            })
    }

    /// The cover `art_id` was asked for, its file is not in the cache, and no file
    /// of the library has that picture. Where it is the cover of servers' tracks
    /// that are kept, it is fetched again from where it came, and whoever asked is
    /// told when it has come (`art_generation`), as for a cover that was made
    /// again. Does not wait: one thread fetches what is asked for again, one cover
    /// after the other, so that a window full of covers is not as many requests to
    /// a server at once.
    pub(super) fn refetch_remote_art(self: &Arc<Self>, art_id: &str) {
        let start = {
            let mut catalog = lock(&self.remote);
            // (The catalog itself, so that its parts are borrowed one by one.)
            let catalog = &mut *catalog;
            // The addresses the cover came from, each with the tracks it is of.
            let mut from: Vec<(String, Vec<TrackId>)> = Vec::new();
            for (id, track) in catalog.tracks.iter() {
                if track.art_id.as_deref() != Some(art_id) {
                    continue;
                }
                let Some((_, Some(url))) = catalog.extra.get(id) else {
                    continue;
                };
                match from.iter_mut().find(|(known, _)| known == url) {
                    Some((_, ids)) => ids.push(*id),
                    None => from.push((url.clone(), vec![*id])),
                }
            }
            // (In an order that does not change from one time to the next.)
            from.sort();
            for (url, ids) in from {
                match catalog.fetching.get_mut(&url) {
                    // On its way already: these tracks wait for it too.
                    Some(waiting) => {
                        for id in ids {
                            if !waiting.contains(&id) {
                                waiting.push(id);
                            }
                        }
                    }
                    None if catalog.asked_again.len() < MAX_COVERS_AT_ONCE => {
                        catalog.fetching.insert(url.clone(), ids);
                        catalog.asked_again.push_back(url);
                    }
                    None => {}
                }
            }
            !catalog.asked_again.is_empty() && !std::mem::replace(&mut catalog.asking_again, true)
        };
        if !start {
            return;
        }
        /// Whatever ends the thread, the next cover that is asked for again starts
        /// another.
        struct Ended(Arc<Inner>);
        impl Drop for Ended {
            fn drop(&mut self) {
                lock(&self.0.remote).asking_again = false;
            }
        }
        let ended = Ended(Arc::clone(self));
        let spawned = std::thread::Builder::new()
            .name("oneum-remote-art".into())
            .spawn(move || {
                let inner = &ended.0;
                loop {
                    let url = {
                        let mut catalog = lock(&inner.remote);
                        match catalog.asked_again.pop_front() {
                            Some(url) => url,
                            // (Said under the same lock: what is asked for from
                            // here on starts a thread of its own.)
                            None => {
                                catalog.asking_again = false;
                                return;
                            }
                        }
                    };
                    if inner.shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    inner.fetch_remote_cover(&url);
                }
            });
        if let Err(err) = spawned {
            // (The thread's closure was dropped, and `Ended` with it.)
            tracing::warn!(%err, "could not start fetching covers again");
            let mut catalog = lock(&self.remote);
            while let Some(url) = catalog.asked_again.pop_front() {
                catalog.fetching.remove(&url);
            }
        }
    }

    fn set_remote_art(&self, ids: &[TrackId], art_url: &str, art_id: &str) {
        {
            let db = lock(&self.db);
            let mut catalog = lock(&self.remote);
            let mut all = (*catalog.tracks).clone();
            for id in ids {
                // Only where the cover is still the one that was asked for.
                let same = catalog
                    .extra
                    .get(id)
                    .is_some_and(|(_, art)| art.as_deref() == Some(art_url));
                let Some(track) = all.get(id).filter(|_| same) else {
                    continue;
                };
                if let Err(err) = db.set_remote_art(-id, Some(art_id)) {
                    tracing::warn!(%err, "could not keep a server track's cover");
                }
                let mut track = (**track).clone();
                track.art_id = Some(art_id.to_owned());
                all.insert(*id, Arc::new(track));
            }
            catalog.tracks = Arc::new(all);
        }
        self.remote_generation.fetch_add(1, Ordering::Release);
        self.art_generation.fetch_add(1, Ordering::Release);
        self.notify();
    }
}
