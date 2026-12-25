//! Songs that are in the library more than once: copies of one file, the same
//! recording in another format, and other editions of a song (live, remastered),
//! shown side by side so that the listener can compare them, listen to them, and
//! take a copy out of the library. Taking one out hands what was done with it to the
//! one that stays, and can be taken back; no music file is touched.
use super::relink::Relinked;
use super::{Library, LibraryError, cue, lock, loudness, normalize, note_merged, scan};
use crate::model::{Track, TrackId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The most groups that are listed (the first ones, by artist and title; and the one
/// that is asked for).
pub const MAX_GROUPS: usize = 2_000;
/// Two files whose lengths are no further apart than this hold the same recording
/// where nothing else tells them apart.
const SAME_LENGTH_MS: u64 = 1_500;

/// How a song of a group is related to the group's first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kinship {
    /// The group's first song: the best sounding one.
    First,
    /// A copy of the same file (the same sound, or where that is not known of both the
    /// same size, length and format).
    Copy,
    /// The same recording in another format (another codec, rate or bit depth, or
    /// another encoding of it).
    OtherFormat,
    /// Another edition of the song: a live recording, a remaster, another version.
    OtherEdition,
}

/// The songs that are in the library more than once, as they are shown.
#[derive(Debug, Clone, Default)]
pub struct Found {
    /// The first [`MAX_GROUPS`] of the groups, and the one that was asked for.
    pub groups: Vec<Group>,
    /// How many more there are.
    pub left_out: usize,
}

/// Songs that are one song, the best sounding first.
#[derive(Debug, Clone)]
pub struct Group {
    /// The song's title as the group goes by (the first song's), and who it is by.
    pub title: String,
    pub artist: String,
    pub songs: Vec<(Arc<Track>, Kinship)>,
}

/// Words that mark an edition in a title's brackets or after a dash: a title that
/// ends in them is the same song as the one without them.
const EDITION_WORDS: &[&str] = &[
    "live",
    "remaster",
    "remastered",
    "mono",
    "stereo",
    "demo",
    "acoustic",
    "version",
    "ver.",
    "edit",
    "deluxe",
    "anniversary",
    "single",
    "album",
    "radio",
    "bonus",
    "라이브",
    "리마스터",
    "버전",
    "실황",
];

/// What a group goes by: the artist and the title without the edition (folded).
type SongKey = (String, String);

/// A name as it is compared: as a search and the artist view compare it, so that a name
/// is one whichever case, width or Unicode form its files write it in (a tag written on
/// a Mac may have its Hangul and accents decomposed).
pub(super) fn folded(text: &str) -> String {
    normalize(text.trim())
}

/// Whether a part of a title (in brackets, or after a dash) names an edition.
fn names_edition(part: &str) -> bool {
    let part = folded(part);
    part.split(|c: char| !c.is_alphanumeric() && c != '.')
        .filter(|word| !word.is_empty())
        .any(|word| EDITION_WORDS.contains(&word) || word.starts_with("remaster"))
        || EDITION_WORDS
            .iter()
            .filter(|word| !word.is_ascii())
            .any(|word| part.contains(word))
}

/// A title without the parts that name an edition at its end: "Song (Live)",
/// "Song [2011 Remaster]" and "Song - Remastered 2009" are all "song".
pub fn title_core(title: &str) -> String {
    let title = folded(title);
    let mut rest = title.as_str();
    loop {
        let trimmed = rest.trim_end();
        let cut = if let Some(open) = trimmed
            .strip_suffix(')')
            .and_then(|inner| inner.rfind('('))
            .or_else(|| trimmed.strip_suffix(']').and_then(|inner| inner.rfind('[')))
        {
            let part = &trimmed[open + 1..trimmed.len() - 1];
            names_edition(part).then_some(open)
        } else {
            trimmed
                .rfind(" - ")
                .filter(|at| names_edition(&trimmed[at + 3..]))
        };
        match cut {
            Some(at) if at > 0 => rest = &trimmed[..at],
            _ => return trimmed.to_string(),
        }
    }
}

/// The order in which the songs of a group are shown: the best sounding first.
/// Of songs that sound alike, the one whose title names no edition comes first.
fn sound_rank(track: &Track) -> impl Ord + use<> {
    (
        std::cmp::Reverse(track.is_lossless()),
        std::cmp::Reverse(track.sample_rate),
        std::cmp::Reverse(track.bit_depth),
        std::cmp::Reverse(track.bitrate_kbps),
        title_core(&track.title) != folded(&track.title),
        track.id,
    )
}

/// How `song` is related to `first` (see [`Kinship`]). `print`: the print of each
/// one's sound, where it is known (`audio::decoder::sound_print`).
fn kinship(first: &Track, song: &Track, print: impl Fn(TrackId) -> Option<[u8; 16]>) -> Kinship {
    let close = first.duration_ms.abs_diff(song.duration_ms) <= SAME_LENGTH_MS;
    let same_title = folded(&first.title) == folded(&song.title);
    let same_file = || {
        // (Every track of a CUE sheet has the size of the file they all lie in: two of
        // them are one stretch of it only where they have one number.)
        let numbers = (
            cue::track_number(&first.path),
            cue::track_number(&song.path),
        );
        let same_stretch = !matches!(numbers, (Some(a), Some(b)) if a != b);
        same_stretch
            && first.codec == song.codec
            && first.sample_rate == song.sample_rate
            && first.bit_depth == song.bit_depth
            && first.file_size == song.file_size
            && first.duration_ms.abs_diff(song.duration_ms) <= 500
    };
    let copy = match (print(first.id), print(song.id)) {
        // Where the sound of both is known, that is what tells, whatever else agrees.
        // (A print is of the start of the sound: the lengths are to agree as well.)
        (Some(a), Some(b)) => a == b && close,
        _ => same_file(),
    };
    if copy {
        Kinship::Copy
    } else if close && same_title {
        Kinship::OtherFormat
    } else {
        Kinship::OtherEdition
    }
}

/// The groups among `tracks` (songs of the library that can be played): songs by
/// one artist whose titles are one title but for the edition (see [`title_core`]),
/// by artist and title. `print`: as for [`kinship`].
pub fn groups(tracks: &[Arc<Track>], print: impl Fn(TrackId) -> Option<[u8; 16]>) -> Vec<Group> {
    let mut by_song: HashMap<SongKey, Vec<Arc<Track>>> = HashMap::new();
    for track in tracks {
        if !track.available || Library::is_remote(track.id) {
            continue;
        }
        let core = title_core(&track.title);
        let artist = folded(&track.artist);
        if core.is_empty() || artist.is_empty() {
            continue;
        }
        by_song
            .entry((artist, core))
            .or_default()
            .push(Arc::clone(track));
    }
    let mut groups: Vec<(SongKey, Vec<Arc<Track>>)> = by_song
        .into_iter()
        .filter(|(_, songs)| songs.len() > 1)
        .collect();
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups
        .into_iter()
        .map(|(_, mut songs)| {
            songs.sort_by_key(|t| sound_rank(t));
            let first = Arc::clone(&songs[0]);
            let mut songs: Vec<(Arc<Track>, Kinship)> = songs
                .into_iter()
                .enumerate()
                .map(|(index, song)| {
                    let kin = match index {
                        0 => Kinship::First,
                        _ => kinship(&first, &song, &print),
                    };
                    (song, kin)
                })
                .collect();
            // (The nearest kin first, each kind the best sounding first.)
            songs.sort_by_key(|(song, kin)| (*kin, sound_rank(song)));
            // (Named after a song whose title names no edition, where there is one.)
            let title = songs
                .iter()
                .map(|(song, _)| &song.title)
                .find(|title| title_core(title) == folded(title))
                .unwrap_or(&first.title)
                .clone();
            Group {
                title,
                artist: first.artist.clone(),
                songs,
            }
        })
        .collect()
}

/// Keeps the first [`MAX_GROUPS`] of the groups, and that of the song that is asked for
/// wherever it stands. Says how many were cut.
fn cut(groups: &mut Vec<Group>, asked: Option<TrackId>) -> usize {
    let mut rest = groups.split_off(groups.len().min(MAX_GROUPS));
    let has_asked = |group: &Group| group.songs.iter().any(|(song, _)| Some(song.id) == asked);
    if let Some(at) = rest.iter().position(has_asked) {
        groups.push(rest.remove(at));
    }
    rest.len()
}

impl Library {
    /// The songs that are in the library more than once (see [`groups`]); of more
    /// groups than are shown at once the first ones, and that of `asked`. Reads the
    /// database (the prints of the songs that are grouped): not for the UI thread.
    pub fn duplicate_groups(&self, asked: Option<TrackId>) -> Found {
        let snapshot = self.snapshot();
        let mut grouped = groups(&snapshot.tracks, |_| None);
        let left_out = cut(&mut grouped, asked);
        let ids: Vec<TrackId> = grouped
            .iter()
            .flat_map(|group| group.songs.iter().map(|(song, _)| song.id))
            .collect();
        let prints: HashMap<TrackId, [u8; 16]> = {
            let db = lock(&self.inner.db);
            ids.into_iter()
                .filter_map(|id| Some((id, db.print_of(id).ok().flatten()?)))
                .collect()
        };
        let songs: Vec<Arc<Track>> = grouped
            .into_iter()
            .flat_map(|group| group.songs.into_iter().map(|(song, _)| song))
            .collect();
        Found {
            groups: groups(&songs, |id| prints.get(&id).copied()),
            left_out,
        }
    }

    /// Takes the song `gone` out of the library, as a copy of `keep`: `keep` takes
    /// over what the listener did with it (its heart, its stars where it has none,
    /// its plays, its places in playlists), as when a missing song is linked to a
    /// file (see [`Library::link_missing`]); and its file is passed by from now on
    /// (see [`Library::remove_tracks`]). The file is not touched. What is returned
    /// takes it back ([`Library::unlink`]). `NotFound` where the file of `keep` is not
    /// there: the copy may be the only one that can still be played. Blocking.
    pub fn fold_copy(&self, gone: TrackId, keep: TrackId) -> Result<Relinked, LibraryError> {
        if gone == keep || Library::is_remote(gone) || Library::is_remote(keep) {
            return Err(LibraryError::NotFound);
        }
        let Some(stays) = self.track(keep) else {
            return Err(LibraryError::NotFound);
        };
        if !stays.available {
            return Err(LibraryError::NotFound);
        }
        // (What the library says of a file is as of its last scan, as in
        // `Library::link_missing`: the scan that is asked for here finds it gone.)
        if !scan::file_is_there(&stays.path) {
            self.rescan();
            return Err(LibraryError::NotFound);
        }
        self.inner.step_in("a copy to be taken out");
        let (song, undo) = {
            let mut db = lock(&self.inner.db);
            // (Looked at now that no scan can write: one may just have found its file
            // under another name, and that is the file to be passed over.)
            let Some(song) = self.track(gone) else {
                return Err(LibraryError::NotFound);
            };
            let Some((row, undo)) = db.fold_track_undoable(keep, gone)? else {
                return Err(LibraryError::NotFound);
            };
            if let Err(err) = db.remember_removed_file(&song.path) {
                // (The song is out of the library; its file may come back with the
                // next scan, as a song of its own.)
                tracing::warn!(%err, "a copy taken out of the library is not remembered");
            }
            note_merged(&self.inner, gone, keep);
            let mut state = lock(&self.inner.state);
            let left = state.remove(gone);
            let mut albums = HashSet::new();
            let now = loudness::insert_merged(&mut state, row, &mut albums);
            if let Some(left) = left {
                // (Its album may be gone with it: a pin on it goes along.)
                state.album_moved(left.album_key, now);
            }
            drop(state);
            loudness::forget_albums(&mut db, &self.inner.state, &albums);
            lock(&self.inner.removed).insert(song.path.clone());
            (song, undo)
        };
        self.inner.reload_playlists();
        self.inner.publish();
        tracing::info!("a copy was taken out of the library");
        Ok(Relinked::of_copy(
            gone,
            keep,
            song.title.clone(),
            song.path.clone(),
            undo,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::test_track;
    use unicode_normalization::UnicodeNormalization;

    fn song(id: TrackId, title: &str, codec: &str, length_ms: u64, size: u64) -> Arc<Track> {
        let mut track = test_track(id);
        track.title = title.into();
        track.codec = codec.into();
        track.duration_ms = length_ms;
        track.file_size = size;
        if codec == "MP3" {
            track.bit_depth = None;
            track.bitrate_kbps = Some(320);
        }
        Arc::new(track)
    }

    #[test]
    fn an_edition_is_named_at_the_end_of_a_title() {
        assert_eq!(title_core("Song (Live)"), "song");
        assert_eq!(title_core("Song [2011 Remaster]"), "song");
        assert_eq!(title_core("Song - Remastered 2009"), "song");
        assert_eq!(title_core("Song (Live) [Remastered]"), "song");
        assert_eq!(title_core("밤편지 (라이브)"), "밤편지");
        // What is not an edition stays: another song, another work.
        assert_eq!(title_core("Song (Remix)"), "song (remix)");
        assert_eq!(
            title_core("Love Me Do - From the film"),
            "love me do - from the film"
        );
        assert_eq!(title_core("(Live)"), "(live)");
    }

    /// The files of one song need not write its name alike: letters in another case,
    /// Hangul and accents composed or not, full-width letters and brackets.
    #[test]
    fn a_name_in_another_unicode_form_is_the_same_name() {
        let by = |id: TrackId, artist: &str, title: &str| {
            let mut track = (*song(id, title, "FLAC", 200_000, 30_000_000)).clone();
            track.artist = artist.into();
            track.duration_ms += 60_000 * u64::from(title.contains('（'));
            Arc::new(track)
        };
        let decomposed = |text: &str| -> String { text.nfd().collect() };
        let tracks = vec![
            by(1, "아이유", "밤편지"),
            by(2, &decomposed("아이유"), &decomposed("밤편지")),
            by(3, "아이유", "밤편지（Live）"),
            by(4, "Beyoncé", "Halo"),
            by(5, &decomposed("BEYONCÉ"), "ＨＡＬＯ"),
        ];
        let found = groups(&tracks, |_| None);
        let ids: Vec<Vec<(TrackId, Kinship)>> = found
            .iter()
            .map(|group| group.songs.iter().map(|(t, kin)| (t.id, *kin)).collect())
            .collect();
        assert_eq!(
            ids,
            [
                vec![(4, Kinship::First), (5, Kinship::Copy)],
                vec![
                    (1, Kinship::First),
                    (2, Kinship::Copy),
                    (3, Kinship::OtherEdition)
                ],
            ]
        );
        assert_eq!(found[1].title, "밤편지");
    }

    #[test]
    fn the_group_that_is_asked_for_is_found_wherever_it_stands() {
        let pairs = |n: usize| -> Vec<Arc<Track>> {
            (0..n * 2)
                .map(|i| {
                    song(
                        i as TrackId,
                        &format!("Song {:05}", i / 2),
                        "FLAC",
                        1_000,
                        1,
                    )
                })
                .collect()
        };
        let found = |n: usize, asked: Option<TrackId>| {
            let mut groups = groups(&pairs(n), |_| None);
            let left_out = cut(&mut groups, asked);
            let last = groups.last().expect("there").songs[0].0.id / 2;
            (groups.len(), last as usize, left_out)
        };
        assert_eq!(found(MAX_GROUPS, None), (MAX_GROUPS, MAX_GROUPS - 1, 0));
        let many = MAX_GROUPS + 3;
        assert_eq!(found(many, None), (MAX_GROUPS, MAX_GROUPS - 1, 3));
        assert_eq!(found(many, Some(7)), (MAX_GROUPS, MAX_GROUPS - 1, 3));
        let last_song = (many * 2 - 1) as TrackId;
        assert_eq!(found(many, Some(last_song)), (MAX_GROUPS + 1, many - 1, 2));
    }

    #[test]
    fn copies_other_formats_and_editions_are_told_apart() {
        let tracks = vec![
            song(1, "Song", "MP3", 200_000, 8_000_000),
            song(2, "Song", "FLAC", 200_400, 30_000_000),
            song(3, "Song", "FLAC", 200_400, 30_000_000),
            song(4, "Song (Live)", "FLAC", 260_000, 40_000_000),
            song(5, "Other", "FLAC", 200_000, 30_000_000),
        ];
        let found = groups(&tracks, |_| None);
        assert_eq!(found.len(), 1, "one song is in the library more than once");
        let kin: Vec<(TrackId, Kinship)> = found[0].songs.iter().map(|(t, k)| (t.id, *k)).collect();
        assert_eq!(
            kin,
            [
                (2, Kinship::First),
                (3, Kinship::Copy),
                (1, Kinship::OtherFormat),
                (4, Kinship::OtherEdition),
            ]
        );
        // The same sound is a copy whatever else differs, where the lengths agree (a
        // print is of the start of the sound only).
        let print = |id: TrackId| matches!(id, 1 | 2 | 4).then_some([7u8; 16]);
        let found = groups(&tracks, print);
        let kin = |id: TrackId| {
            found[0]
                .songs
                .iter()
                .find(|(t, _)| t.id == id)
                .expect("there")
                .1
        };
        assert_eq!(kin(1), Kinship::Copy);
        assert_eq!(kin(4), Kinship::OtherEdition);
        // Two sounds that are known to differ are no copies, whatever else agrees.
        let print = |id: TrackId| Some([id as u8; 16]);
        let found = groups(&tracks, print);
        let kin: Vec<Kinship> = found[0].songs.iter().map(|(_, kin)| *kin).collect();
        assert!(!kin.contains(&Kinship::Copy), "{kin:?}");
        // Nor are two tracks of one CUE sheet of one length: both have the size of the
        // file they lie in. The same track of a copy of the sheet is one.
        let track_of = |id: TrackId, path: &str, title: &str| {
            let mut track = (*song(id, title, "FLAC", 200_000, 300_000_000)).clone();
            track.path = path.into();
            Arc::new(track)
        };
        let sheet = [
            track_of(1, "/m/album.cue/01", "Song"),
            track_of(2, "/m/album.cue/02", "Song (Live)"),
            track_of(3, "/copy/album.cue/01", "Song"),
        ];
        let found = groups(&sheet, |_| None);
        let kin: Vec<(TrackId, Kinship)> = found[0].songs.iter().map(|(t, k)| (t.id, *k)).collect();
        assert_eq!(
            kin,
            [
                (1, Kinship::First),
                (3, Kinship::Copy),
                (2, Kinship::OtherEdition),
            ]
        );
        // Songs that cannot be played, of a server, or of another artist are not in it.
        let mut gone = (*tracks[2]).clone();
        gone.available = false;
        let mut other = (*tracks[0]).clone();
        other.artist = "Someone".into();
        let found = groups(
            &[tracks[1].clone(), Arc::new(gone), Arc::new(other)],
            |_| None,
        );
        assert!(found.is_empty());
    }
}
