//! The app's own library data as one file, to keep or to take to another device: what
//! was listened to (play counts, last plays, the plays the statistics go by), dates
//! added, favourites, ratings, what was corrected of songs' details, where long songs
//! were left off, playlists and saved searches.
//!
//! The file names a song by the end of its path, from its music folder's own name on
//! ("Music/Artist/Album/01 Song.flac"), not by where that folder lies: it fits a copy
//! of the music on another computer or on a phone, and nothing in it tells of a place
//! on the device it was written on. Taking a file in merges, as the Apple Music import
//! does: the higher count, the later play, the earlier date added, a rating where the
//! song has none here, a correction of what is not corrected here, the place saved
//! later; twice changes nothing more. Music files are neither read nor changed by any
//! of this.
//!
//! The app's own copies of its database are taken in the same way (see `restore`).
use super::{Library, LibraryError, ListIn, Place, apple, lock};
use crate::model::{Correction, Play, Track, TrackId};
use crate::storage::db::{Brought, MAX_LISTENED_MS, PlaceRow};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::Arc;
use unicode_normalization::UnicodeNormalization;

/// A file larger than this is not library data. (What the app writes for a hundred
/// thousand songs is some twenty megabytes. A file is read whole and taken apart in
/// memory, which takes a few times its size: on a phone not much more than this.)
pub const MAX_FILE_BYTES: u64 = 128 << 20;
/// The most plays a song is taken to have: one that plays without a pause for twenty
/// years does not reach it. A larger count is a damaged file's, not the song's, and
/// the higher of two counts is kept for good.
const MAX_PLAY_COUNT: u32 = 1_000_000;
/// The most plays remembered one by one that are read, the latest of them: more than
/// the history keeps, and no more than a file of the app's holds.
const MAX_PLAYS: usize = 100_000;
/// The most playlists that are read, the first of them, and the longest name one is
/// given: a file that holds more is damaged, and every list that comes in is looked
/// for among those that are here while the database is held.
const MAX_PLAYLISTS: usize = 10_000;
const MAX_NAME_CHARS: usize = 300;
/// The most songs of a playlist that are read, its first: what a playlist read from
/// a file of its own may hold.
const MAX_PLAYLIST_SONGS: usize = super::m3u::MAX_ENTRIES;
/// What the file says it is.
const FORMAT: &str = "oneum-library-data";
/// The version this build writes, and the newest it reads.
pub const VERSION: u32 = 1;
/// What a playlist is marked with whose name is taken by another list.
const MARK: &str = "2";
/// The longest and the deepest name that is looked for under another name (see
/// `match_elsewhere`): no file's path is longer than 4,096 bytes on any system, and
/// no library lies this deep. A name beyond either is a damaged file's. Every part of
/// a name is an end that is looked up, so one of a hundred thousand parts would take
/// the time and the memory of a library of that many songs.
const MAX_NAME_BYTES: usize = 4096;
const MAX_NAME_PARTS: usize = 64;

/// The file as a whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryData {
    pub format: String,
    pub version: u32,
    /// Unix seconds.
    pub written_at: i64,
    /// Each song says whether its name begins with its music folder's own name (see
    /// [`Song::without_folder`]). Left out by the builds that did not know of it: of
    /// their names it cannot be told (see `Library::import_data`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub folders_told: bool,
    pub songs: Vec<Song>,
    /// The plays that are remembered one by one: `(index into songs, unix seconds)`,
    /// oldest first.
    #[serde(default)]
    pub plays: Vec<(u32, i64)>,
    /// How long each of `plays` was listened to, in their order, in milliseconds
    /// (`null`: not known; see `model::Play`). Left out where none is known; a list of
    /// another length than `plays` tells nothing. (Beside `plays`, not in it: a build
    /// that does not know of this reads the file as before.)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listened: Vec<Option<u64>>,
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub searches: Vec<Search>,
}

/// What the library knows of one song beyond what its file says.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Song {
    /// The song's file, as [`song_key`] names it.
    pub file: String,
    /// The name begins with no music folder's own name: a song of a music folder
    /// without one (the top of a drive), or of no music folder. Left out for every
    /// other song. It tells how much of the name has to be found again where the
    /// music lies elsewhere (see `match_elsewhere`), in a file that says so as a
    /// whole ([`LibraryData::folders_told`]).
    #[serde(default, skip_serializing_if = "is_false")]
    pub without_folder: bool,
    /// For someone who reads the file; the song is not found by it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub plays: u32,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<i64>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub favorite: bool,
    /// 1 to 5 stars; 0 (left out): none.
    #[serde(default, skip_serializing_if = "is_no_rating")]
    pub rating: u8,
    /// What the listener corrected of its details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected: Option<Corrected>,
    /// Where it was left off, in milliseconds, and when that was (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_off: Option<(u64, i64)>,
}

/// What the listener corrected of a song's details (`model::Correction`), as the file
/// has it: only the fields that are corrected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Corrected {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    /// 0: corrected to no year (so the two numbers below).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
}

impl Corrected {
    /// `None` for a correction of nothing.
    fn of(correction: &Correction) -> Option<Self> {
        (!correction.is_empty()).then(|| Self {
            title: correction.title.clone(),
            artist: correction.artist.clone(),
            album: correction.album.clone(),
            album_artist: correction.album_artist.clone(),
            genre: correction.genre.clone(),
            year: (correction.year)
                .map(|year| year.and_then(|year| u32::try_from(year).ok()).unwrap_or(0)),
            disc: correction.disc.map(Option::unwrap_or_default),
            track: correction.track.map(Option::unwrap_or_default),
        })
    }

    /// The correction, without what nobody can have typed (a damaged file's: a title
    /// of nothing, a year of six digits). Texts are cut where those of files are.
    fn correction(&self) -> Correction {
        let text = |text: &Option<String>| text.as_deref().map(super::tags::kept_text);
        let number = |number: Option<u32>, most: u32| {
            (number.filter(|number| *number <= most)).map(|number| Some(number).filter(|n| *n > 0))
        };
        Correction {
            title: text(&self.title).filter(|title| !title.is_empty()),
            artist: text(&self.artist),
            album: text(&self.album),
            album_artist: text(&self.album_artist),
            genre: text(&self.genre),
            year: number(self.year, 9999).map(|year| year.map(u32::cast_signed)),
            disc: number(self.disc, 999),
            track: number(self.track, 999),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub name: String,
    /// Indexes into the file's songs, in the playlist's order. Empty: the list was
    /// empty where the file was written (a list whose songs the file does not hold is
    /// not written at all).
    pub songs: Vec<u32>,
}

/// A saved search ("smart playlist").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Search {
    pub name: String,
    pub query: String,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

fn is_no_rating(rating: &u8) -> bool {
    *rating == 0
}

/// Why a file was not taken in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreadable {
    /// Not the app's library data.
    NotData,
    /// Written by a later version of the app, in a form this one does not know.
    Newer,
}

/// What an export wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DataExport {
    pub songs: usize,
    pub playlists: usize,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataImport {
    /// Songs of the file that are in the library.
    pub matched: usize,
    /// Songs of the file that are not.
    pub unmatched: usize,
    /// Songs of the file that were left alone because their name fits more than one
    /// song, of the file or of the library (two music folders of the same name, say):
    /// which is which cannot be told, and what one of them was given must not go to
    /// the other.
    pub ambiguous: usize,
    /// Playlists made.
    pub playlists: usize,
    /// Playlists of the file none of whose songs is in the library: not made.
    pub playlists_without_songs: usize,
    /// Songs whose details were corrected by it.
    pub corrected: usize,
    /// Songs of which it is known by it where they were left off.
    pub places: usize,
    /// The albums that are gone by the corrections, each with the one its songs are
    /// on now (see `Corrected::album_keys_changed` of `library::correct`).
    pub album_keys_changed: Vec<(u64, u64)>,
    /// The file's saved searches: the settings keep those, so they are for the caller
    /// to take in.
    pub searches: Vec<Search>,
}

/// How the file names a song: its path below its music folder, the folder's own name
/// first, with `/` between the parts ("Music/Artist/Album/01 Song.flac"). A song of no
/// music folder (a file that was opened by itself) is named by its file's name
/// alone: the folders above it may tell of the person or the device. A track of a
/// CUE sheet has the sheet's file name before its number there ("Disc.cue/03"): the
/// number alone would be the third track of any sheet.
pub fn song_key(root: Option<&Path>, path: &Path) -> String {
    song_name(root, path).0
}

/// [`song_key`], and whether the name begins with the music folder's own name (not
/// so for a song of no music folder, and for one of a folder without a name of its
/// own: the top of a drive).
fn song_name(root: Option<&Path>, path: &Path) -> (String, bool) {
    let parts = |path: &Path| -> Vec<String> {
        path.components()
            .filter_map(|part| match part {
                Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect()
    };
    let all = parts(path);
    let (kept, with_folder) =
        match root.and_then(|root| Some((root, path.strip_prefix(root).ok()?))) {
            Some((root, below)) => {
                let named = root.file_name().is_some();
                (parts(below).len() + usize::from(named), named)
            }
            None if super::cue::sheet_of(path).is_some() => (2, false),
            None => (1, false),
        };
    (all[all.len().saturating_sub(kept)..].join("/"), with_folder)
}

/// A song of a library as the file names it.
pub(super) struct Named {
    pub(super) id: TrackId,
    /// See [`song_key`].
    key: String,
    /// Whether the name begins with its music folder's own name (see `song_name`).
    with_folder: bool,
    pub(super) track: Arc<Track>,
}

/// Every song of `tracks` with the name the file gives it ([`song_key`]), in the order
/// of those names. `roots`: the music folders, by their ids.
pub(super) fn named<'a>(
    roots: &HashMap<i64, &Path>,
    tracks: impl Iterator<Item = &'a Arc<Track>>,
) -> Vec<Named> {
    let mut songs: Vec<Named> = tracks
        .filter(|track| crate::model::http_address(&track.path).is_none())
        .map(|track| {
            let root = track.root_id.and_then(|id| roots.get(&id).copied());
            let (key, with_folder) = song_name(root, &track.path);
            Named {
                id: track.id,
                key,
                with_folder,
                track: Arc::clone(track),
            }
        })
        .collect();
    songs.sort_by(|a, b| a.key.cmp(&b.key));
    songs
}

/// What a library knows of its songs, by their ids: this one, or a copy of its
/// database.
pub(super) struct Known {
    pub(super) corrections: HashMap<TrackId, Correction>,
    pub(super) places: HashMap<TrackId, (u64, i64)>,
    pub(super) plays: Vec<Play>,
    pub(super) playlists: Vec<(String, Vec<TrackId>)>,
}

/// Library data as the file holds it: `ours` are the library's songs, `known` what it
/// knows of them, `searches` the saved searches.
pub(super) fn data_of(ours: &[Named], known: Known, searches: &[Search]) -> LibraryData {
    let index: HashMap<TrackId, u32> = ours
        .iter()
        .enumerate()
        .map(|(at, song)| (song.id, at as u32))
        .collect();
    let songs: Vec<Song> = ours
        .iter()
        .map(|song| Song {
            file: song.key.clone(),
            without_folder: !song.with_folder,
            title: song.track.title.clone(),
            plays: song.track.play_count,
            last_played: song.track.last_played_at,
            added: Some(song.track.added_at),
            favorite: song.track.favorite,
            rating: song.track.rating,
            corrected: known.corrections.get(&song.id).and_then(Corrected::of),
            left_off: known.places.get(&song.id).copied(),
        })
        .collect();
    let (plays, mut listened): (Vec<(u32, i64)>, Vec<Option<u64>>) = known
        .plays
        .into_iter()
        .filter_map(|(id, at, listened)| Some(((*index.get(&id)?, at), listened)))
        .unzip();
    if listened.iter().all(Option::is_none) {
        listened.clear();
    }
    // A list of songs the file does not hold (those of a media server) is left out:
    // in the file it would be a list that was empty, and come back as one.
    let playlists: Vec<Playlist> = known
        .playlists
        .into_iter()
        .filter_map(|(name, items)| {
            let songs: Vec<u32> = items
                .iter()
                .filter_map(|id| index.get(id).copied())
                .collect();
            (!songs.is_empty() || items.is_empty()).then_some(Playlist { name, songs })
        })
        .collect();
    LibraryData {
        format: FORMAT.into(),
        version: VERSION,
        written_at: super::unix_now(),
        folders_told: true,
        songs,
        plays,
        listened,
        playlists,
        searches: searches.to_vec(),
    }
}

/// Finds the songs of a file among the songs here that go by other names: the same
/// music below a music folder of another name, or lying deeper or less deep in one
/// (a "Music" folder that is the music folder on one device and a folder inside it
/// on the other).
///
/// A name is a music folder's own name and the path below it. So two names are of
/// the same file where one of them, without that first part, is the end of the
/// other: everything below the music folder is the same, on the side that has less
/// above it. Never by the file's name alone (the end is at least a folder and the
/// file, or the whole of a name that begins with no folder), and only where it holds
/// for one song of the file and one song here; where more than one fits, none is
/// taken (they are `doubtful`). Letter case and the way accents and Hangul are
/// composed do not count.
///
/// Not by the last two or three parts alone, as another player's export is matched
/// (`apple::match_by_tail`): "CD1/01.flac" is the first track of a first disc of any
/// artist, and what one of them was given (stars, plays, a place in a playlist)
/// would go to the other for good. That is right for an export whose folders are
/// another program's; the app's own names say where a song lies in full.
///
/// Both are `(id, name, whether the name begins with a music folder's name)`. Of
/// the names of a file that does not say so (an earlier build's) none is taken to:
/// see `Library::import_data`. A name no path can be (`MAX_NAME_BYTES`,
/// `MAX_NAME_PARTS`) is not looked for at all.
fn match_elsewhere(
    theirs: &[(u32, &str, bool)],
    ours: &[(TrackId, &str, bool)],
) -> apple::TailMatch<u32, TrackId> {
    /// A name as it is compared: its parts composed and in small letters, with `/`
    /// between them, and where each part begins. An end of the name is then a piece
    /// of this text, not a text of its own.
    struct Parts {
        text: String,
        starts: Vec<usize>,
    }
    impl Parts {
        fn of(name: &str) -> Self {
            let none = || Parts {
                text: String::new(),
                starts: Vec::new(),
            };
            let mut parts = none();
            if name.len() > MAX_NAME_BYTES {
                return parts;
            }
            for part in name.split('/').filter(|part| !part.is_empty()) {
                if parts.starts.len() == MAX_NAME_PARTS {
                    return none();
                }
                if !parts.starts.is_empty() {
                    parts.text.push('/');
                }
                parts.starts.push(parts.text.len());
                parts
                    .text
                    .push_str(&part.nfc().collect::<String>().to_lowercase());
            }
            parts
        }
        /// Every end of the name of at least two parts, the whole of it first.
        fn ends(&self) -> impl Iterator<Item = &str> {
            let ends = self.starts.len().saturating_sub(1);
            self.starts[..ends].iter().map(|start| &self.text[*start..])
        }
        /// What of the name has to be the end of another: all below its music
        /// folder, where that is at least a folder and the file.
        fn below(&self, with_folder: bool) -> Option<&str> {
            match self.starts[..] {
                [_, below, _, ..] if with_folder => Some(&self.text[below..]),
                [_, _, ..] => Some(&self.text),
                _ => None,
            }
        }
    }
    fn by_text<'a>(texts: &[Option<&'a str>]) -> HashMap<&'a str, Vec<usize>> {
        let mut by_text: HashMap<&str, Vec<usize>> = HashMap::new();
        for (at, text) in texts.iter().enumerate() {
            if let Some(text) = text {
                by_text.entry(text).or_default().push(at);
            }
        }
        by_text
    }
    /// The names that end with what lies below the folder of a name of the other
    /// side (`wanted`), by that end: the first two of them, as more than one is all
    /// that counts. (Not every end of every name: that many texts are many times
    /// the size of the file they come from.)
    fn by_end<'a>(
        names: &[Parts],
        wanted: &HashMap<&'a str, Vec<usize>>,
    ) -> HashMap<&'a str, Vec<usize>> {
        let mut by_end: HashMap<&str, Vec<usize>> = HashMap::new();
        for (at, name) in names.iter().enumerate() {
            for end in name.ends() {
                if let Some((end, _)) = wanted.get_key_value(end) {
                    let those = by_end.entry(*end).or_default();
                    if those.len() < 2 {
                        those.push(at);
                    }
                }
            }
        }
        by_end
    }
    /// The songs of the other side that fit one song: none, one, or more than one
    /// (which ones no longer matters).
    #[derive(Clone, Copy, PartialEq)]
    enum Fits {
        None,
        One(usize),
        Many,
    }
    impl Fits {
        fn add(&mut self, those: Option<&Vec<usize>>) {
            for &at in those.into_iter().flatten().take(2) {
                *self = match *self {
                    Fits::None => Fits::One(at),
                    Fits::One(known) if known == at => Fits::One(at),
                    _ => Fits::Many,
                };
            }
        }
    }
    // The songs of `others` that fit each song of `names`: those that end with what
    // lies below its folder, and those of which what lies below theirs is its end.
    fn fits(
        names: &[Parts],
        below_names: &[Option<&str>],
        others_by_end: &HashMap<&str, Vec<usize>>,
        others_by_below: &HashMap<&str, Vec<usize>>,
    ) -> Vec<Fits> {
        names
            .iter()
            .zip(below_names)
            .map(|(name, below)| {
                let mut fits = Fits::None;
                if let Some(below) = below {
                    fits.add(others_by_end.get(below));
                }
                for end in name.ends() {
                    fits.add(others_by_below.get(end));
                }
                fits
            })
            .collect()
    }

    let their_parts: Vec<Parts> = theirs.iter().map(|(_, name, _)| Parts::of(name)).collect();
    let our_parts: Vec<Parts> = ours.iter().map(|(_, name, _)| Parts::of(name)).collect();
    let their_below: Vec<Option<&str>> = their_parts
        .iter()
        .zip(theirs)
        .map(|(parts, (_, _, with_folder))| parts.below(*with_folder))
        .collect();
    let our_below: Vec<Option<&str>> = our_parts
        .iter()
        .zip(ours)
        .map(|(parts, (_, _, with_folder))| parts.below(*with_folder))
        .collect();
    let (theirs_by_below, ours_by_below) = (by_text(&their_below), by_text(&our_below));
    let for_theirs = fits(
        &their_parts,
        &their_below,
        &by_end(&our_parts, &theirs_by_below),
        &ours_by_below,
    );
    let for_ours = fits(
        &our_parts,
        &our_below,
        &by_end(&their_parts, &ours_by_below),
        &theirs_by_below,
    );
    let mut found = HashMap::new();
    let mut doubtful = HashSet::new();
    for (at, fits) in for_theirs.iter().enumerate() {
        match *fits {
            Fits::None => {}
            Fits::One(ours_at) if for_ours[ours_at] == Fits::One(at) => {
                found.insert(theirs[at].0, ours[ours_at].0);
            }
            _ => {
                doubtful.insert(theirs[at].0);
            }
        }
    }
    apple::TailMatch { found, doubtful }
}

/// Reads the file. Songs, plays and playlists that point at nothing are left out (a
/// playlist that was empty where the file was written is kept).
pub fn parse(bytes: &[u8]) -> Result<LibraryData, Unreadable> {
    /// What every version of the file begins with.
    #[derive(Deserialize)]
    struct Head {
        format: String,
        version: u32,
    }
    let head: Head = serde_json::from_slice(bytes).map_err(|_| Unreadable::NotData)?;
    if head.format != FORMAT || head.version == 0 {
        return Err(Unreadable::NotData);
    }
    if head.version > VERSION {
        return Err(Unreadable::Newer);
    }
    let mut data: LibraryData = serde_json::from_slice(bytes).map_err(|_| Unreadable::NotData)?;
    // Moments no listener's library has (1970, a time before it or far ahead): a
    // damaged file's, not the song's. Taken in, an "added" of 0 would be kept over
    // the real one for good (the earlier of two is kept), and reckoning with one far
    // out goes over the edge of the numbers.
    let now = super::unix_now();
    for song in &mut data.songs {
        song.added = song.added.filter(|at| plausible_moment(*at, now));
        song.last_played = song.last_played.filter(|at| plausible_moment(*at, now));
        // (As with the moments: a count no listener reaches is not known, not kept.)
        if song.plays > MAX_PLAY_COUNT {
            song.plays = 0;
        }
        song.left_off = (song.left_off).filter(|(_, at)| plausible_moment(*at, now));
    }
    let songs = data.songs.len();
    let known = |index: &u32| (*index as usize) < songs;
    if data.listened.len() != data.plays.len() {
        data.listened.clear();
    }
    let kept: Vec<bool> = data
        .plays
        .iter()
        .map(|(song, at)| known(song) && plausible_moment(*at, now))
        .collect();
    let mut keep = kept.iter();
    data.plays.retain(|_| *keep.next().unwrap_or(&true));
    let mut keep = kept.iter();
    data.listened.retain(|_| *keep.next().unwrap_or(&true));
    // A time listened no play lasts is not known: added up for the statistics, a few
    // of them go over the edge of the numbers.
    for listened in &mut data.listened {
        *listened = listened.filter(|ms| *ms <= MAX_LISTENED_MS);
    }
    // (Oldest first: the latest are at the end.)
    let beyond = data.plays.len().saturating_sub(MAX_PLAYS);
    data.plays.drain(..beyond);
    if !data.listened.is_empty() {
        data.listened.drain(..beyond);
    }
    data.playlists.retain_mut(|playlist| {
        let empty = playlist.songs.is_empty();
        playlist.songs.retain(known);
        !playlist.name.trim().is_empty() && (empty || !playlist.songs.is_empty())
    });
    data.playlists.truncate(MAX_PLAYLISTS);
    for playlist in &mut data.playlists {
        playlist.songs.truncate(MAX_PLAYLIST_SONGS);
        if let Some((end, _)) = playlist.name.char_indices().nth(MAX_NAME_CHARS) {
            playlist.name.truncate(end);
        }
    }
    data.searches
        .retain(|search| !search.name.trim().is_empty() && !search.query.trim().is_empty());
    Ok(data)
}

/// A moment (Unix seconds) a song can have been added or played at: from 1990 (before
/// any digital music library) to a day from now (a clock a little ahead).
pub(crate) fn plausible_moment(at: i64, now: i64) -> bool {
    const FROM_1990: i64 = 631_152_000;
    (FROM_1990..=now.saturating_add(86_400)).contains(&at)
}

fn unreadable(why: Unreadable) -> LibraryError {
    let (kind, text) = match why {
        Unreadable::NotData => (
            std::io::ErrorKind::InvalidData,
            "not the app's library data",
        ),
        Unreadable::Newer => (
            std::io::ErrorKind::Unsupported,
            "library data of a later version of the app",
        ),
    };
    LibraryError::Io(std::io::Error::new(kind, text))
}

/// Whether an import failed because the file is of a later version of the app (as
/// against a file that is not library data at all, or cannot be read).
pub fn is_of_a_later_version(error: &LibraryError) -> bool {
    matches!(error, LibraryError::Io(error) if error.kind() == std::io::ErrorKind::Unsupported)
}

fn composed(text: &str) -> String {
    text.nfc().collect()
}

impl Library {
    /// Every song of the library as the file names it (see [`named`]).
    fn songs_by_key(&self) -> Vec<Named> {
        let state = lock(&self.inner.state);
        let roots: HashMap<i64, &Path> = state
            .roots
            .iter()
            .map(|root| (root.id, root.path.as_path()))
            .collect();
        named(&roots, state.tracks.values().map(|entry| &entry.track))
    }

    /// Writes the library's own data to `dest` (see the module). `searches` are the
    /// saved searches, which the settings keep. Blocking.
    pub fn export_data(
        &self,
        dest: &Path,
        searches: &[Search],
    ) -> Result<DataExport, LibraryError> {
        let ours = self.songs_by_key();
        let corrections = (lock(&self.inner.state).corrections.iter())
            .map(|(id, (correction, _))| (*id, correction.clone()))
            .collect();
        let (places, plays) = {
            let db = lock(&self.inner.db);
            (db.resume_points_dated()?, db.plays_since(i64::MIN)?)
        };
        let playlists = lock(&self.inner.playlists)
            .iter()
            .map(|playlist| {
                let items = playlist.items.iter().map(|item| item.track_id).collect();
                (playlist.name.clone(), items)
            })
            .collect();
        let known = Known {
            corrections,
            places: places.into_iter().collect(),
            plays,
            playlists,
        };
        let data = data_of(&ours, known, searches);
        let bytes = serde_json::to_vec(&data)
            .map_err(|error| LibraryError::Io(std::io::Error::other(error)))?;
        super::write_chosen(dest, &bytes)?;
        let written = DataExport {
            songs: data.songs.len(),
            playlists: data.playlists.len(),
        };
        tracing::info!(
            songs = written.songs,
            playlists = written.playlists,
            "library data written"
        );
        Ok(written)
    }

    /// Takes in library data that [`Self::export_data`] wrote, here or on another
    /// device. A song is found by the name the file gives it; failing that by what
    /// lies below its music folder, where the folder has another name here or lies
    /// deeper or less deep (see `match_elsewhere`). Either way only where the name
    /// belongs to one song of the file and one here: two music folders of the same
    /// name give two songs one name, and neither is taken for the other. What the file knows is
    /// merged into what the library knows, and the playlists are made (one that was
    /// empty too); songs that are not in the library, and those that cannot be told
    /// apart, are counted, not added. Blocking.
    pub fn import_data(&self, file: &Path) -> Result<DataImport, LibraryError> {
        let bytes = crate::storage::files::read_bounded(file, MAX_FILE_BYTES)?
            .ok_or_else(|| unreadable(Unreadable::NotData))?;
        let data = parse(&bytes).map_err(unreadable)?;
        drop(bytes);
        self.take_in(data, HashMap::new())
    }

    /// Merges library data into the library (see [`Self::import_data`]). `same`: songs
    /// of it (their indexes) that are known to be songs here, and which.
    pub(super) fn take_in(
        &self,
        data: LibraryData,
        same: HashMap<u32, TrackId>,
    ) -> Result<DataImport, LibraryError> {
        let ours = self.songs_by_key();
        // A name that two songs answer to, here or in the file, finds none of them.
        let mut by_key: HashMap<String, Option<TrackId>> = HashMap::new();
        for Named { id, key, .. } in &ours {
            by_key
                .entry(composed(key))
                .and_modify(|one| *one = None)
                .or_insert(Some(*id));
        }
        let keys: Vec<String> = data.songs.iter().map(|song| composed(&song.file)).collect();
        let mut in_file: HashMap<&str, usize> = HashMap::new();
        for key in &keys {
            *in_file.entry(key).or_default() += 1;
        }
        let mut found = same;
        let known: HashSet<TrackId> = found.values().copied().collect();
        let mut doubtful: HashSet<u32> = HashSet::new();
        for (at, key) in keys.iter().enumerate() {
            if found.contains_key(&(at as u32)) {
                continue;
            }
            match by_key.get(key) {
                Some(Some(id)) if in_file[key.as_str()] == 1 && !known.contains(id) => {
                    found.insert(at as u32, *id);
                }
                Some(_) => {
                    doubtful.insert(at as u32);
                }
                None => {}
            }
        }
        let taken: HashSet<TrackId> = found.values().copied().collect();
        // A file of an earlier build does not say which of its names begin with a
        // music folder's name: nearly all do, but one written where the music folder
        // was the top of a drive begins with the artist's folder, and without that
        // part it is any artist's album of that name. So none is taken to begin with
        // one: such a name is found by the whole of it (below a folder here, or
        // where what lies below a folder here is its end), which finds a song under
        // a music folder of another name as well.
        let theirs: Vec<(u32, &str, bool)> = data
            .songs
            .iter()
            .enumerate()
            .filter(|(at, _)| !found.contains_key(&(*at as u32)))
            .map(|(at, song)| {
                let with_folder = data.folders_told && !song.without_folder;
                (at as u32, song.file.as_str(), with_folder)
            })
            .collect();
        let rest: Vec<(TrackId, &str, bool)> = ours
            .iter()
            .filter(|song| !taken.contains(&song.id))
            .map(|song| (song.id, song.key.as_str(), song.with_folder))
            .collect();
        // (The songs whose name was in doubt go in as well: what lies below their
        // folders is as much in doubt, and no other song of the file is to be taken
        // for theirs.)
        let elsewhere = match_elsewhere(&theirs, &rest);
        found.extend(elsewhere.found);
        doubtful.extend(elsewhere.doubtful);
        doubtful.retain(|at| !found.contains_key(at));

        let rows: Vec<crate::storage::db::ListeningRow> = data
            .songs
            .iter()
            .enumerate()
            .filter_map(|(at, song)| {
                let id = *found.get(&(at as u32))?;
                Some((
                    id,
                    song.plays,
                    song.last_played,
                    song.added,
                    song.favorite,
                    song.rating,
                ))
            })
            .collect();
        // The songs here that go by a name in doubt: a list with such a song is known
        // by any of them (see `ListIn::is`).
        let mut of_name: HashMap<&str, HashSet<TrackId>> = doubtful
            .iter()
            .map(|&at| (keys[at as usize].as_str(), HashSet::new()))
            .collect();
        if !of_name.is_empty() {
            for song in &ours {
                if let Some(songs) = of_name.get_mut(composed(&song.key).as_str()) {
                    songs.insert(song.id);
                }
            }
        }
        let place = |song: &u32| match found.get(song) {
            Some(id) => Some(Place::Song(*id)),
            None if doubtful.contains(song) => {
                let songs = of_name.get(keys[*song as usize].as_str())?;
                Some(Place::OneOf(songs))
            }
            None => None,
        };
        let playlists: Vec<ListIn> = data
            .playlists
            .iter()
            .map(|playlist| ListIn {
                name: playlist.name.clone(),
                places: playlist.songs.iter().filter_map(place).collect(),
                empty_there: playlist.songs.is_empty(),
            })
            .collect();
        let playlists_without_songs = playlists
            .iter()
            .filter(|list| !list.empty_there && list.tracks().is_empty())
            .count();
        // The plays themselves, for the statistics and for what was heard last.
        let plays: Vec<crate::model::Play> = data
            .plays
            .iter()
            .enumerate()
            .filter_map(|(nth, (song, at))| {
                let listened = data.listened.get(nth).copied().flatten();
                Some((*found.get(song)?, *at, listened))
            })
            .collect();
        let (mut corrections, mut places) = (Vec::new(), Vec::new());
        let lengths: HashMap<TrackId, u64> = ours
            .iter()
            .map(|song| (song.id, song.track.duration_ms))
            .collect();
        for (at, song) in data.songs.iter().enumerate() {
            let Some(&id) = found.get(&(at as u32)) else {
                continue;
            };
            if let Some(corrected) = &song.corrected {
                corrections.push((id, corrected.correction()));
            }
            // (A place beyond the song's end is none: another file of the name.)
            if let Some((position_ms, saved_at)) = song.left_off
                && lengths.get(&id).is_some_and(|length| position_ms < *length)
            {
                places.push((id, position_ms, saved_at) as PlaceRow);
            }
        }
        // All of it at once, or none of it (see `Library::take_over`).
        let taken = self.take_over(
            Brought {
                rows: &rows,
                plays: &plays,
                corrections: &corrections,
                places: &places,
            },
            &playlists,
            MARK,
        )?;

        let (matched, ambiguous) = (found.len(), doubtful.len());
        tracing::info!(
            matched,
            ambiguous,
            playlists = taken.playlists,
            corrected = taken.corrected,
            places = taken.places,
            "library data taken in"
        );
        Ok(DataImport {
            matched,
            unmatched: data.songs.len() - matched - ambiguous,
            ambiguous,
            playlists: taken.playlists,
            playlists_without_songs,
            corrected: taken.corrected,
            places: taken.places,
            album_keys_changed: taken.album_keys_changed,
            searches: data.searches,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_is_named_from_its_music_folder_on() {
        let root = Path::new("/Users/someone/Music");
        assert_eq!(
            song_key(
                Some(root),
                Path::new("/Users/someone/Music/아이유/앨범/01 곡.flac")
            ),
            "Music/아이유/앨범/01 곡.flac"
        );
        // Right below the folder.
        assert_eq!(
            song_key(Some(root), Path::new("/Users/someone/Music/a.mp3")),
            "Music/a.mp3"
        );
        // A folder without a name of its own (the top of a drive).
        assert_eq!(
            song_key(Some(Path::new("/")), Path::new("/Artist/Album/a.mp3")),
            "Artist/Album/a.mp3"
        );
        // Of no music folder, or of one it does not lie in: its file's name alone
        // (the folders above it are the person's, not the library's).
        assert_eq!(
            song_key(None, Path::new("/Volumes/Stick/x/y/z/a.mp3")),
            "a.mp3"
        );
        assert_eq!(
            song_key(Some(root), Path::new("/elsewhere/b/a.mp3")),
            "a.mp3"
        );
    }

    /// A track of a CUE sheet that was opened by itself is named by its sheet's file
    /// and its number: by the number alone it was the third track of any sheet, and
    /// what one disc's was given went to another's on the next device.
    #[test]
    fn a_sheets_track_of_no_music_folder_is_named_with_its_sheet() {
        assert_eq!(
            song_key(None, Path::new("/Volumes/Stick/x/Live 1975.cue/03")),
            "Live 1975.cue/03"
        );
        assert_eq!(
            song_key(
                Some(Path::new("/Users/someone/Music")),
                Path::new("/elsewhere/Live 1975.CUE/03")
            ),
            "Live 1975.CUE/03"
        );
        // In a music folder it is named like every song, its sheet a part of it.
        assert_eq!(
            song_key(
                Some(Path::new("/Users/someone/Music")),
                Path::new("/Users/someone/Music/Band/Live 1975.cue/03")
            ),
            "Music/Band/Live 1975.cue/03"
        );
        // A file that only looks like a number is a file.
        assert_eq!(song_key(None, Path::new("/x/Album/03")), "03");
        assert!(song_name(Some(Path::new("/Music")), Path::new("/Music/a.mp3")).1);
        assert!(!song_name(Some(Path::new("/")), Path::new("/a/b.mp3")).1);
        assert!(!song_name(None, Path::new("/x/Live.cue/03")).1);
    }

    /// The same music under names that are not the same: below a music folder of
    /// another name, or deeper or less deep in one. What lies below the music folder
    /// has to be the same, all of it, on the side that has less above it; the last
    /// folder and the file's name alone do not make two songs one.
    #[test]
    fn songs_are_found_by_what_lies_below_their_music_folder() {
        let fits_told = |theirs: &[(&str, bool)], ours: &[(&str, bool)]| {
            let theirs: Vec<(u32, &str, bool)> = theirs
                .iter()
                .zip(0..)
                .map(|((name, with_folder), at)| (at, *name, *with_folder))
                .collect();
            let ours: Vec<(TrackId, &str, bool)> = ours
                .iter()
                .zip(100..)
                .map(|((name, with_folder), id)| (id, *name, *with_folder))
                .collect();
            let matched = match_elsewhere(&theirs, &ours);
            let mut found: Vec<(u32, TrackId)> = matched.found.into_iter().collect();
            found.sort();
            let mut doubtful: Vec<u32> = matched.doubtful.into_iter().collect();
            doubtful.sort();
            (found, doubtful)
        };
        // (The names of a file: each begins with its music folder's name.)
        let fits = |theirs: &[&str], ours: &[(&str, bool)]| {
            let theirs: Vec<(&str, bool)> = theirs.iter().map(|name| (*name, true)).collect();
            fits_told(&theirs, ours)
        };
        let none = (Vec::new(), Vec::new());
        // Another name for the music folder; case and the way Hangul is put together.
        assert_eq!(
            fits(
                &[
                    "Music/Bach/CD1/01.flac",
                    "Music/\u{1112}\u{1161}\u{11ab}/a.MP3"
                ],
                &[("노래/한/A.mp3", true), ("노래/bach/cd1/01.flac", true)]
            ),
            (vec![(0, 101), (1, 100)], vec![])
        );
        // The music folder of one is a folder inside the other's, either way round,
        // and under another name as well.
        assert_eq!(
            fits(
                &["Music/Bach/CD1/01.flac"],
                &[("Stuff/Music/Bach/CD1/01.flac", true)]
            ),
            (vec![(0, 100)], vec![])
        );
        assert_eq!(
            fits(
                &["Stuff/Music/Bach/CD1/01.flac"],
                &[("노래/Bach/CD1/01.flac", true)]
            ),
            (vec![(0, 100)], vec![])
        );
        // Another artist's disc of the same name, another folder above the album:
        // other songs, whatever their last two or three parts say.
        assert_eq!(
            fits(
                &["Music/Bach/CD1/01.flac", "Music/Bach/Works/CD1/02.flac"],
                &[
                    ("Music/Mozart/CD1/01.flac", true),
                    ("Music/Mozart/Works/CD1/02.flac", true)
                ]
            ),
            none
        );
        // An album that lies right below the music folder fits wherever the album
        // is here; where it is here twice, neither is taken.
        assert_eq!(
            fits(
                &["Music/Album/01.flac"],
                &[("노래/Artist/Album/01.flac", true)]
            ),
            (vec![(0, 100)], vec![])
        );
        assert_eq!(
            fits(
                &["Music/Album/01.flac"],
                &[
                    ("노래/One/Album/01.flac", true),
                    ("노래/Two/Album/01.flac", true)
                ]
            ),
            (vec![], vec![0])
        );
        // Two of the file that fit one song here: neither.
        assert_eq!(
            fits(
                &["Music/Album/01.flac", "Backup/Music/Album/01.flac"],
                &[("노래/Album/01.flac", true)]
            ),
            (vec![], vec![0, 1])
        );
        // A file's name alone is never enough, with or without a folder's name.
        assert_eq!(fits(&["Music/01.flac"], &[("노래/01.flac", true)]), none);
        assert_eq!(fits(&["01.flac"], &[("Music/Album/01.flac", true)]), none);
        assert_eq!(fits(&["Music/Album/01.flac"], &[("01.flac", false)]), none);
        // A name here that begins with no folder's name (the top of a drive, a
        // sheet's track opened by itself) is the end of theirs whole, or nothing.
        assert_eq!(
            fits(
                &["Music/Artist/Album/01.flac", "Music/Other/Album/01.flac"],
                &[("Artist/Album/01.flac", false)]
            ),
            (vec![(0, 100)], vec![])
        );
        assert_eq!(
            fits(
                &["Music/Other/Album/01.flac"],
                &[("Artist/Album/01.flac", false)]
            ),
            none
        );
        assert_eq!(
            fits(&["Music/Band/Live.cue/03"], &[("Live.cue/03", false)]),
            (vec![(0, 100)], vec![])
        );
        assert_eq!(
            fits(
                &["Other.cue/03"],
                &[("Live.cue/03", false), ("Music/Other.cue/03", true)]
            ),
            (vec![(0, 101)], vec![])
        );
        // The same name but for its case, right below the folder.
        assert_eq!(
            fits(&["Music/a.MP3"], &[("music/A.mp3", true)]),
            (vec![(0, 100)], vec![])
        );
        // The same of a name of the file that says it begins with no folder's name
        // (written where the music folder is the top of a drive): its first part is
        // the artist's folder, and another artist's album is not taken for it.
        assert_eq!(
            fits_told(
                &[("Artist/Album/01.flac", false)],
                &[("Music/Other/Album/01.flac", true)]
            ),
            none
        );
        assert_eq!(
            fits_told(
                &[("Artist/Album/01.flac", false)],
                &[
                    ("Music/Other/Album/01.flac", true),
                    ("Music/Artist/Album/01.flac", true)
                ]
            ),
            (vec![(0, 101)], vec![])
        );
        // Both at the top of a drive, under names that differ in case alone.
        assert_eq!(
            fits_told(
                &[("Artist/Album/01.FLAC", false)],
                &[("artist/album/01.flac", false)]
            ),
            (vec![(0, 100)], vec![])
        );
    }

    /// A name no file's path can be (deeper or longer than any) is a damaged file's:
    /// it is not taken apart to be looked for elsewhere, where every part of it is
    /// an end to look up. A name with a hundred thousand parts is read and nothing
    /// more; names as deep as a library's are found as before.
    #[test]
    fn a_name_no_path_can_be_is_not_looked_for_elsewhere() {
        let fits = |theirs: &str, ours: &str| {
            let matched = match_elsewhere(&[(0, theirs, true)], &[(100, ours, true)]);
            (matched.found.len(), matched.doubtful.len())
        };
        let deep = |folder: &str, parts: usize| format!("{folder}/{}01.flac", "d/".repeat(parts));
        assert_eq!(fits(&deep("Music", 20), &deep("노래", 20)), (1, 0));
        assert_eq!(fits(&deep("Music", 100), &deep("노래", 100)), (0, 0));
        let long = |folder: &str| format!("{folder}/{}/01.flac", "x".repeat(5_000));
        assert_eq!(fits(&long("Music"), &long("노래")), (0, 0));
        assert_eq!(fits(&deep("Music", 100_000), "노래/d/01.flac"), (0, 0));
        assert_eq!(fits("Music/d/01.flac", &deep("노래", 100_000)), (0, 0));
    }

    /// A song whose name begins with no music folder's name is written as such, and
    /// read back as such, in a file that says of itself that it tells this. A file
    /// that does not (an earlier build's) is read as one that does not, and both
    /// are still files of the first version, which an earlier build reads.
    #[test]
    fn a_name_without_a_folders_name_is_told_in_the_file() {
        let mut data = sample();
        data.songs[1].without_folder = true;
        let text = serde_json::to_string(&data).unwrap();
        assert!(
            text.contains(r#"{"file":"Music/A/B/2.flac","without_folder":true}"#),
            "{text}"
        );
        assert_eq!(text.matches("without_folder").count(), 1, "{text}");
        assert!(
            text.starts_with(
                r#"{"format":"oneum-library-data","version":1,"written_at":1800000000,"folders_told":true,"#
            ),
            "{text}"
        );
        let read = parse(text.as_bytes()).unwrap();
        assert!(read.folders_told);
        assert!(read.songs[1].without_folder && !read.songs[0].without_folder);
        // An earlier build's file: nothing of the kind in it.
        let earlier = r#"{"format":"oneum-library-data","version":1,"written_at":5,
            "songs":[{"file":"Artist/Album/1.flac"}]}"#;
        let read = parse(earlier.as_bytes()).unwrap();
        assert!(!read.folders_told);
        data.folders_told = false;
        assert!(
            !serde_json::to_string(&data)
                .unwrap()
                .contains("folders_told")
        );
    }

    fn sample() -> LibraryData {
        LibraryData {
            format: FORMAT.into(),
            version: VERSION,
            written_at: 1_800_000_000,
            folders_told: true,
            songs: vec![
                Song {
                    file: "Music/A/B/1.flac".into(),
                    without_folder: false,
                    title: "One".into(),
                    plays: 3,
                    last_played: Some(1_700_000_000),
                    added: Some(1_600_000_000),
                    favorite: true,
                    rating: 4,
                    corrected: Some(Corrected {
                        title: Some("하나".into()),
                        year: Some(0),
                        track: Some(3),
                        ..Corrected::default()
                    }),
                    left_off: Some((61_000, 1_700_000_100)),
                },
                Song {
                    file: "Music/A/B/2.flac".into(),
                    ..Song::default()
                },
            ],
            plays: vec![(0, 1_700_000_000)],
            listened: vec![Some(123_000)],
            playlists: vec![Playlist {
                name: "드라이브".into(),
                songs: vec![1, 0],
            }],
            searches: vec![Search {
                name: "Loved".into(),
                query: "fav:yes".into(),
            }],
        }
    }

    /// Moments no library has (1970, before it, far ahead) are a damaged file's:
    /// read as not known, and plays at them are left out.
    #[test]
    fn moments_no_library_has_are_left_out() {
        let mut data = sample();
        data.songs[0].added = Some(0);
        data.songs[0].last_played = Some(-9_000_000_000_000_000);
        data.songs[1].added = Some(i64::MAX);
        data.plays = vec![(0, 1_700_000_000), (1, 0), (0, i64::MIN)];
        data.listened = vec![Some(1), Some(2), Some(3)];
        let read = parse(&serde_json::to_vec(&data).unwrap()).unwrap();
        assert_eq!(read.songs[0].added, None);
        assert_eq!(read.songs[0].last_played, None);
        assert_eq!(read.songs[1].added, None);
        assert_eq!(read.plays, [(0, 1_700_000_000)]);
        assert_eq!(read.listened, [Some(1)]);
        // What a library has is kept as it is.
        let read = parse(&serde_json::to_vec(&sample()).unwrap()).unwrap();
        assert_eq!(read.songs[0].added, Some(1_600_000_000));
        assert_eq!(read.songs[0].last_played, Some(1_700_000_000));
    }

    /// What a damaged file says that no library holds is not taken as it is: a time
    /// listened no play lasts and a count of plays no listener reaches are not
    /// known, a name as long as a page is cut, and of more lists, songs in a list
    /// and plays than a library keeps the first (of plays: the latest) are read.
    #[test]
    fn what_no_library_holds_is_left_out_or_cut() {
        let mut data = sample();
        data.songs[0].plays = u32::MAX;
        data.songs[1].plays = MAX_PLAY_COUNT;
        data.plays = vec![(0, 1_700_000_000), (1, 1_700_000_001), (0, 1_700_000_002)];
        data.listened = vec![
            Some(u64::MAX),
            Some(MAX_LISTENED_MS),
            Some(MAX_LISTENED_MS + 1),
        ];
        data.playlists[0].name = "가".repeat(MAX_NAME_CHARS + 7);
        let read = parse(&serde_json::to_vec(&data).unwrap()).unwrap();
        assert_eq!(read.songs[0].plays, 0);
        assert_eq!(read.songs[1].plays, MAX_PLAY_COUNT);
        assert_eq!(read.listened, [None, Some(MAX_LISTENED_MS), None]);
        assert_eq!(read.playlists[0].name, "가".repeat(MAX_NAME_CHARS));
        assert_eq!(read.playlists[0].songs, [1, 0]);

        let mut many = sample();
        many.playlists = (0..MAX_PLAYLISTS + 3)
            .map(|n| Playlist {
                name: format!("L{n}"),
                songs: vec![0],
            })
            .collect();
        many.playlists[0].songs = vec![1; MAX_PLAYLIST_SONGS + 5];
        many.plays = (0..MAX_PLAYS + 4)
            .map(|n| (0, 1_600_000_000 + n as i64))
            .collect();
        many.listened = (0..MAX_PLAYS + 4).map(|n| Some(n as u64)).collect();
        let read = parse(&serde_json::to_vec(&many).unwrap()).unwrap();
        assert_eq!(read.playlists.len(), MAX_PLAYLISTS);
        assert_eq!(read.playlists[0].songs.len(), MAX_PLAYLIST_SONGS);
        assert_eq!(read.playlists[MAX_PLAYLISTS - 1].name, "L9999");
        assert_eq!(read.plays.len(), MAX_PLAYS);
        assert_eq!(read.plays[0], (0, 1_600_000_004));
        assert_eq!(read.listened.len(), MAX_PLAYS);
        assert_eq!(read.listened[0], Some(4));
        // Without the times (an earlier build's file) the plays are cut all the same.
        many.listened.clear();
        let read = parse(&serde_json::to_vec(&many).unwrap()).unwrap();
        assert_eq!(read.plays.len(), MAX_PLAYS);
        assert!(read.listened.is_empty());
    }

    #[test]
    fn what_is_written_is_read_back_the_same() {
        let data = sample();
        let bytes = serde_json::to_vec(&data).unwrap();
        assert_eq!(parse(&bytes), Ok(data));
        // Nothing of a song that has nothing to tell but its name.
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains(r#"{"file":"Music/A/B/2.flac"}"#), "{text}");
        // Only the fields that are corrected are named.
        let corrected = r#""corrected":{"title":"하나","year":0,"track":3}"#;
        assert!(text.contains(corrected), "{text}");
    }

    /// A correction goes into the file and comes back as it was: a field that is
    /// corrected to nothing is not one that is not corrected.
    #[test]
    fn a_correction_goes_through_the_file_as_it_was() {
        assert_eq!(Corrected::of(&Correction::default()), None);
        let correction = Correction {
            title: Some("제목".into()),
            album_artist: Some(String::new()),
            year: Some(None),
            disc: Some(Some(2)),
            ..Correction::default()
        };
        let written = Corrected::of(&correction).unwrap();
        assert_eq!(written.correction(), correction);
    }

    /// What nobody can have typed (a damaged file's) is no correction.
    #[test]
    fn what_nobody_can_have_typed_is_no_correction() {
        let damaged = Corrected {
            title: Some("  ".into()),
            artist: Some("가".repeat(5_000)),
            genre: Some(" Jazz\0".into()),
            year: Some(123_456),
            disc: Some(1_000),
            track: Some(u32::MAX),
            ..Corrected::default()
        };
        let read = damaged.correction();
        assert_eq!(read.title, None);
        assert_eq!(read.artist.unwrap().chars().count(), 1_000);
        assert_eq!(read.genre.as_deref(), Some("Jazz"));
        assert_eq!((read.year, read.disc, read.track), (None, None, None));

        let mut data = sample();
        data.songs[0].left_off = Some((5, 12));
        let read = parse(&serde_json::to_vec(&data).unwrap()).unwrap();
        assert_eq!(read.songs[0].left_off, None);
    }

    #[test]
    fn what_is_not_library_data_is_refused_and_a_later_version_is_told_apart() {
        for text in [
            "",
            "{}",
            "[1,2,3]",
            r#"{"format":"something-else","version":1,"written_at":0,"songs":[]}"#,
            r#"{"format":"oneum-library-data","version":0,"written_at":0,"songs":[]}"#,
            r#"{"format":"oneum-library-data","version":1}"#,
            r#"{"format":"oneum-library-data","version":1,"written_at":0,"songs":"none"}"#,
        ] {
            assert_eq!(parse(text.as_bytes()), Err(Unreadable::NotData), "{text}");
        }
        let later = r#"{"format":"oneum-library-data","version":2,"something":"new"}"#;
        assert_eq!(parse(later.as_bytes()), Err(Unreadable::Newer));
        assert!(is_of_a_later_version(&unreadable(Unreadable::Newer)));
        assert!(!is_of_a_later_version(&unreadable(Unreadable::NotData)));
    }

    /// How long plays were listened to stands beside the plays: it stays with its
    /// play when plays that point at nothing are left out, a list of another length
    /// tells nothing, and a file without it (an earlier build's) reads as before.
    #[test]
    fn how_long_plays_were_listened_to_stays_with_its_play() {
        let file = |listened: &str| {
            format!(
                r#"{{"format":"oneum-library-data","version":1,"written_at":5,
                "songs":[{{"file":"a/b/c.mp3","plays":2}}],
                "plays":[[0,1700000010],[7,1700000011],[0,1700000012]]{listened}}}"#
            )
        };
        let data = parse(file(r#","listened":[1000,2000,null]"#).as_bytes()).expect("reads");
        assert_eq!(data.plays, [(0, 1_700_000_010), (0, 1_700_000_012)]);
        assert_eq!(data.listened, [Some(1000), None]);
        let data = parse(file(r#","listened":[1000]"#).as_bytes()).expect("reads");
        assert_eq!(data.plays, [(0, 1_700_000_010), (0, 1_700_000_012)]);
        assert!(data.listened.is_empty());
        let data = parse(file("").as_bytes()).expect("reads");
        assert_eq!(data.plays.len(), 2);
        assert!(data.listened.is_empty());
        // Where none is known, the file does not hold the list at all.
        let mut written = sample();
        written.listened.clear();
        let text = serde_json::to_string(&written).unwrap();
        assert!(!text.contains("listened"), "{text}");
    }

    #[test]
    fn what_points_at_nothing_is_left_out() {
        let text = r#"{"format":"oneum-library-data","version":1,"written_at":5,
            "songs":[{"file":"a/b/c.mp3","plays":2}],
            "plays":[[0,1700000010],[7,1700000011]],
            "playlists":[{"name":"Kept","songs":[0,9,0]},{"name":"Gone","songs":[4]},{"name":" ","songs":[0]},{"name":"Nothing yet","songs":[]}],
            "searches":[{"name":"","query":"x"},{"name":"n","query":" "},{"name":"n","query":"q"}],
            "later":"fields of a later build are passed over"}"#;
        let data = parse(text.as_bytes()).expect("reads");
        assert_eq!(data.plays, [(0, 1_700_000_010)]);
        // A list whose songs are all gone is left out; one that was empty is kept.
        let names: Vec<&str> = data.playlists.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Kept", "Nothing yet"]);
        assert_eq!(data.playlists[0].songs, [0, 0]);
        assert!(data.playlists[1].songs.is_empty());
        assert_eq!(
            data.searches,
            [Search {
                name: "n".into(),
                query: "q".into()
            }]
        );
    }
}
