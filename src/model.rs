//! Value types shared between modules.
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Stable identifier of a track (SQLite rowid). Never reused for a different file while
/// the row exists; survives rescans and relinking of moved files.
pub type TrackId = i64;

/// A play that was counted: the track, when it was counted (Unix seconds), and how
/// long it was listened to, in milliseconds of sound that came out (see
/// `PlayerHost::record_listened`). `None`: not known, which is so for every play that
/// a version of the app counted that did not note it.
pub type Play = (TrackId, i64, Option<u64>);

/// The address a track's "path" stands for when the track is on a media server of the
/// network rather than in a file: such a track's `http://` address travels where a
/// file's path does (see `library::remote`).
pub fn http_address(path: &std::path::Path) -> Option<&str> {
    let text = path.to_str()?;
    // (`https://` too: a network folder of a NAS may be at such an address.)
    ["http://", "https://"]
        .iter()
        .any(|scheme| {
            text.get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        })
        .then_some(text)
}

/// What the listener corrected of a song's details in the library (see
/// `library::correct`): kept in the app's database and laid over what the file's tags
/// say, never written to the file. `None` in a field: that field is as the file has
/// it. A correction outlives a new tag in the file; it is let go once the file's tag
/// says what it says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Correction {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    /// The year; `Some(None)`: no year, whatever the file says (so the two below).
    pub year: Option<Option<i32>>,
    /// The disc number.
    pub disc: Option<Option<u32>>,
    /// The track number.
    pub track: Option<Option<u32>>,
}

impl Correction {
    /// Whether it corrects nothing.
    pub fn is_empty(&self) -> bool {
        *self == Correction::default()
    }

    /// The correction without what the file's tags say already (`file`): those fields
    /// are let go.
    pub fn beyond(&self, file: &FileText) -> Correction {
        let text =
            |corrected: &Option<String>, tag: &str| corrected.clone().filter(|value| value != tag);
        Correction {
            title: text(&self.title, &file.title),
            artist: text(&self.artist, &file.artist),
            album: text(&self.album, &file.album),
            album_artist: text(&self.album_artist, &file.album_artist),
            genre: text(&self.genre, &file.genre),
            year: self.year.filter(|value| *value != file.year),
            disc: self.disc.filter(|value| *value != file.disc_no),
            track: self.track.filter(|value| *value != file.track_no),
        }
    }

    /// The correction, and where it says nothing of a field what `other` says of it.
    pub(crate) fn or(&self, other: &Correction) -> Correction {
        let text = |own: &Option<String>, other: &Option<String>| own.clone().or(other.clone());
        Correction {
            title: text(&self.title, &other.title),
            artist: text(&self.artist, &other.artist),
            album: text(&self.album, &other.album),
            album_artist: text(&self.album_artist, &other.album_artist),
            genre: text(&self.genre, &other.genre),
            year: self.year.or(other.year),
            disc: self.disc.or(other.disc),
            track: self.track.or(other.track),
        }
    }

    /// Whether two files say the same of everything that is corrected here: what is
    /// corrected of the one is then as wrong in the other.
    pub(crate) fn corrects_alike(&self, one: &FileText, other: &FileText) -> bool {
        (self.title.is_none() || one.title == other.title)
            && (self.artist.is_none() || one.artist == other.artist)
            && (self.album.is_none() || one.album == other.album)
            && (self.album_artist.is_none() || one.album_artist == other.album_artist)
            && (self.genre.is_none() || one.genre == other.genre)
            && (self.year.is_none() || one.year == other.year)
            && (self.disc.is_none() || one.disc_no == other.disc_no)
            && (self.track.is_none() || one.track_no == other.track_no)
    }

    /// Lays the correction over `track` (as its file has it). `compilation`: the
    /// file's compilation flag, which the album the song is put on is told by.
    pub(crate) fn lay_over(&self, track: &mut Track, compilation: bool) {
        for (corrected, field) in [
            (&self.title, &mut track.title),
            (&self.album, &mut track.album),
            (&self.genre, &mut track.genre),
        ] {
            if let Some(value) = corrected {
                field.clone_from(value);
            }
        }
        // (The names the file's tag held as several values are not those of the
        // corrected text.)
        if let Some(artist) = &self.artist {
            track.artist.clone_from(artist);
            Credits::change(&mut track.credits, |credits| credits.artists.clear());
        }
        if let Some(album_artist) = &self.album_artist {
            track.album_artist.clone_from(album_artist);
            Credits::change(&mut track.credits, |credits| credits.album_artists.clear());
        }
        if let Some(year) = self.year {
            track.year = year;
        }
        if let Some(disc) = self.disc {
            track.disc_no = disc;
        }
        if let Some(number) = self.track {
            track.track_no = number;
        }
        if self.album.is_some() || self.album_artist.is_some() {
            track.album_key = crate::library::album_key(
                &track.album,
                &track.album_artist,
                compilation,
                &track.path,
            );
        }
    }
}

/// The details of a song that can be corrected, as its file has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileText {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub album_key: u64,
    pub genre: String,
    pub year: Option<i32>,
    pub disc_no: Option<u32>,
    pub track_no: Option<u32>,
    pub credits: Option<Arc<Credits>>,
}

impl FileText {
    /// Those of `track`, which is as its file has it.
    pub(crate) fn of(track: &Track) -> Self {
        Self {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            album_artist: track.album_artist.clone(),
            album_key: track.album_key,
            genre: track.genre.clone(),
            year: track.year,
            disc_no: track.disc_no,
            track_no: track.track_no,
            credits: track.credits.clone(),
        }
    }

    /// Puts them back into `track`, which holds corrections.
    pub(crate) fn put_back(&self, track: &mut Track) {
        track.title.clone_from(&self.title);
        track.artist.clone_from(&self.artist);
        track.album.clone_from(&self.album);
        track.album_artist.clone_from(&self.album_artist);
        track.album_key = self.album_key;
        track.genre.clone_from(&self.genre);
        track.year = self.year;
        track.disc_no = self.disc_no;
        track.track_no = self.track_no;
        track.credits.clone_from(&self.credits);
    }
}

/// What a file's tags name beyond what every song has. Most songs have none of it:
/// a track holds `None` then, and so does its row in the database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credits {
    /// The names in the artist tag, where it holds them as several values: the text
    /// of the tag (`Track::artist`) has them joined with ", ", which is a part of
    /// names too ("Earth, Wind & Fire"), so they cannot be told apart from it again.
    /// Empty where the tag holds one value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    /// The same of the album artist tag.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub album_artists: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub composers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conductors: Vec<String>,
    /// The work a classical track is part of ("Symphony No. 5").
    #[serde(skip_serializing_if = "String::is_empty")]
    pub work: String,
}

impl Credits {
    /// As a track holds them: `None` when there is nothing in them.
    pub fn kept(self) -> Option<Arc<Credits>> {
        (self != Credits::default()).then(|| Arc::new(self))
    }

    fn change(credits: &mut Option<Arc<Credits>>, change: impl FnOnce(&mut Credits)) {
        if let Some(held) = credits {
            let mut changed = (**held).clone();
            change(&mut changed);
            *credits = changed.kept();
        }
    }
}

/// ReplayGain values read from existing tags. Gains are in dB, peaks are linear (1.0 = full scale).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplayGainTags {
    pub track_gain_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain_db: Option<f32>,
    pub album_peak: Option<f32>,
}

/// One audio file known to the library.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub id: TrackId,
    /// Original path exactly as found on disk (never normalised).
    pub path: PathBuf,
    /// Music folder this track was found under; `None` for individually opened files.
    pub root_id: Option<i64>,
    /// False when the file is missing or its drive is disconnected.
    pub available: bool,
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    /// Identity of the album this track belongs to (see ARCHITECTURE.md, "앨범 식별").
    pub album_key: u64,
    pub disc_no: Option<u32>,
    pub track_no: Option<u32>,
    pub year: Option<i32>,
    pub genre: String,
    /// What the tags name beyond this; `None`: nothing.
    pub credits: Option<Arc<Credits>>,
    pub duration_ms: u64,
    /// Codec name for display and the support table: "MP3", "FLAC", "PCM", "AAC", "ALAC", "Vorbis".
    pub codec: String,
    /// Container name: "MP3", "FLAC", "WAV", "AIFF", "MP4", "Ogg".
    pub container: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub file_size: u64,
    pub mtime_ns: i64,
    pub replaygain: ReplayGainTags,
    /// Leveling values the app measured itself for a file without such tags (see
    /// `library::loudness`); kept in the app's database, never written to the file.
    pub measured: Option<ReplayGainTags>,
    /// The app tried to measure the file as it is and could not read it: not tried
    /// again until the file changes (a rescan replaces the track), comes back after
    /// having been away, or the app restarts.
    pub unmeasurable: bool,
    /// What the file check found for the file as it is (see `library::check`); kept
    /// in the app's database.
    pub check: Option<FileCheck>,
    /// Cached cover image id (hex), if the track has artwork.
    pub art_id: Option<String>,
    pub favorite: bool,
    /// The listener's rating: 1 to 5 stars, 0 for none. Kept in the app's database,
    /// never written to the file.
    pub rating: u8,
    pub play_count: u32,
    /// Unix seconds.
    pub last_played_at: Option<i64>,
    /// Unix seconds.
    pub added_at: i64,
}

/// What the file check found (see `library::check`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FileCheck {
    pub verdict: CheckVerdict,
    /// Dynamic range (the "DR" value), when the file has enough audio to tell.
    pub dr: Option<f32>,
    /// True peak (1.0 = full scale), measured on the audio oversampled.
    pub true_peak: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckVerdict {
    /// Decoded to the end without an error, and the checksum the file carries for its
    /// audio (FLAC's MD5) matches.
    Verified,
    /// Decoded to the end without an error; the file carries no checksum to compare.
    Decoded,
    /// Undecodable parts, a checksum that does not match, or audio missing at the end.
    Damaged,
}

impl CheckVerdict {
    pub fn code(self) -> i64 {
        match self {
            CheckVerdict::Verified => 0,
            CheckVerdict::Decoded => 1,
            CheckVerdict::Damaged => 2,
        }
    }

    pub fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(CheckVerdict::Verified),
            1 => Some(CheckVerdict::Decoded),
            2 => Some(CheckVerdict::Damaged),
            _ => None,
        }
    }
}

impl Track {
    /// The file that stands for the track on disk, without reading anything: its own
    /// file, or for a track of a CUE sheet the sheet (whose folder is the album's).
    pub fn file(&self) -> &Path {
        crate::library::cue::backing_file(&self.path)
    }

    /// The audio file the track is read from: its own file, or for a track of a CUE
    /// sheet the sheet's audio file (the sheet is read to find it).
    pub fn audio_file(&self) -> Cow<'_, Path> {
        crate::library::cue::real_file(&self.path)
    }

    /// The sample rate playback runs at: the file's own, except for DSD, which plays as
    /// the PCM it is converted to.
    pub fn playback_rate(&self) -> u32 {
        if self.codec.starts_with("DSD") {
            crate::audio::dsd::pcm_rate(self.sample_rate).unwrap_or(self.sample_rate)
        } else {
            self.sample_rate
        }
    }

    /// True for formats that keep the recording as it was made: FLAC, ALAC, PCM,
    /// WavPack, Monkey's Audio, DSD. (WavPack's lossy mode is not played, so a WavPack
    /// song in the library is a lossless one.)
    pub fn is_lossless(&self) -> bool {
        matches!(
            self.codec.as_str(),
            "FLAC" | "ALAC" | "PCM" | "WavPack" | "APE"
        ) || self.codec.starts_with("DSD")
    }

    /// True for a recording finer than a CD's: lossless, with more than 16 bits or
    /// more than 48 kHz (DSD, whose rate is millions, is one).
    pub fn is_hires(&self) -> bool {
        self.is_lossless()
            && (self.bit_depth.is_some_and(|bits| bits > 16) || self.sample_rate > 48_000)
    }

    /// The values volume leveling works with: the file's tags, and where a gain is
    /// missing there, what the app measured. A gain always comes with the peak from
    /// the same source.
    pub fn leveling(&self) -> ReplayGainTags {
        let mut values = self.replaygain;
        if let Some(measured) = self.measured {
            if values.track_gain_db.is_none() {
                values.track_gain_db = measured.track_gain_db;
                values.track_peak = measured.track_peak;
            }
            if values.album_gain_db.is_none() {
                values.album_gain_db = measured.album_gain_db;
                values.album_peak = measured.album_peak;
            }
        }
        values
    }

    /// True when the file's tags give no track gain, so that measuring it would help.
    pub fn wants_measuring(&self) -> bool {
        self.replaygain.track_gain_db.is_none() && self.measured.is_none() && !self.unmeasurable
    }
}

/// A track with plausible values everywhere, for tests that only care about a few.
#[cfg(test)]
pub(crate) fn test_track(id: TrackId) -> Track {
    Track {
        id,
        path: PathBuf::from(format!("/music/{id:03}.flac")),
        root_id: Some(1),
        available: true,
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album_artist: String::new(),
        album: "Album".into(),
        album_key: 1,
        disc_no: None,
        track_no: Some(id as u32),
        year: None,
        genre: String::new(),
        credits: None,
        duration_ms: 180_000,
        codec: "FLAC".into(),
        container: "FLAC".into(),
        sample_rate: 44_100,
        channels: 2,
        bit_depth: Some(16),
        bitrate_kbps: Some(900),
        file_size: 1,
        mtime_ns: 1,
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_come_before_what_was_measured() {
        let mut track = test_track(1);
        assert!(track.wants_measuring());
        assert_eq!(track.leveling(), ReplayGainTags::default());
        track.measured = Some(ReplayGainTags {
            track_gain_db: Some(-5.0),
            track_peak: Some(0.9),
            album_gain_db: Some(-4.0),
            album_peak: Some(0.95),
        });
        assert!(!track.wants_measuring());
        assert_eq!(track.leveling(), track.measured.expect("set above"));
        // A tagged track gain keeps its own peak (even an unknown one); the album
        // values, which the tags do not have, come from the measurement.
        track.replaygain.track_gain_db = Some(-7.5);
        let values = track.leveling();
        assert_eq!(values.track_gain_db, Some(-7.5));
        assert_eq!(values.track_peak, None);
        assert_eq!(values.album_gain_db, Some(-4.0));
        assert_eq!(values.album_peak, Some(0.95));
        assert!(!track.wants_measuring());
    }

    /// The album's gain in the tags is not the track's own: such a file is still one
    /// to measure (and the measuring run takes it, see `library::loudness`), until it
    /// has been measured or could not be.
    #[test]
    fn the_albums_gain_alone_leaves_a_track_to_measure() {
        let mut track = test_track(1);
        track.replaygain.album_gain_db = Some(-8.0);
        assert!(track.wants_measuring());
        track.unmeasurable = true;
        assert!(!track.wants_measuring());
        track.unmeasurable = false;
        track.measured = Some(ReplayGainTags {
            track_gain_db: Some(-5.0),
            track_peak: Some(0.9),
            album_gain_db: None,
            album_peak: None,
        });
        assert!(!track.wants_measuring());
        let values = track.leveling();
        assert_eq!(
            (values.track_gain_db, values.album_gain_db),
            (Some(-5.0), Some(-8.0))
        );
    }
}
