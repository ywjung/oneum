//! The library driven through random sequences of everything that happens to it at once:
//! what the files on the disk do (added, tagged anew, moved, renamed, copied, replaced,
//! gone, back), what the listener does (hearts, stars, plays, playlists, corrections,
//! links, copies taken out, songs removed), folders that come, go and are away for a
//! while, and the app closed and opened in the middle.
//!
//! No sequence is written down with what should come of it. What is checked holds after
//! any of them:
//! - what the library shows is what its database holds: opened anew from a copy of it,
//!   it shows the same, down to the last field of every song and list;
//! - after a scan its songs are the files that are there, with what those say;
//! - a scan of folders in which nothing changed changes nothing and reads no file;
//! - what the listener gave is with the song, or with the one it was taken into, and
//!   goes only with a song that the listener removed or that nothing holds on to;
//! - what is taken back leaves the library as if it had never been done;
//! - what is written to a file (the library's data, a playlist) and read again, by this
//!   library or another over the same files, is what it was;
//! - none of it depends on whether an edit or a scan came first.
//!
//! And what the screens ask of the library (searches, orders, albums and artists,
//! statistics, the radio, copies) is compared with what one gets by going through its
//! songs one by one.
//!
//! More sequences for a longer search, and one of them again:
//! `ONEUM_MODEL_SEEDS=2000 cargo test --test library_model`,
//! `ONEUM_MODEL_FIRST=17 ONEUM_MODEL_SEEDS=1 …`.

#[path = "library_support.rs"]
mod support;

use oneum::library::correct::{Change, Corrected, FieldChange};
use oneum::library::duplicates::{self, Kinship};
use oneum::library::radio;
use oneum::library::relink::Relinked;
use oneum::library::smart::Rules;
use oneum::library::stats;
use oneum::library::{Library, LibraryPaths, LibrarySnapshot, SortKey, album_key};
use oneum::model::{Correction, Credits, Track, TrackId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use support::*;
use unicode_normalization::UnicodeNormalization;

/// The seeds a test runs by: a few, or what the environment asks for.
fn seeds(few: u64) -> std::ops::RangeInclusive<u64> {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let first = number("ONEUM_MODEL_FIRST").unwrap_or(1);
    first..=first + number("ONEUM_MODEL_SEEDS").unwrap_or(few) - 1
}

/// xorshift64*: the same seed gives the same sequence.
#[derive(Clone)]
struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        dice.next();
        dice
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            ((self.next() >> 16) % n as u64) as usize
        }
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T>(&mut self, of: &'a [T]) -> Option<&'a T> {
        of.get(self.below(of.len()))
    }

    fn one<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

// ---- the files ---------------------------------------------------------------------------

/// What a music file says and sounds like.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Song {
    title: &'static str,
    artist: &'static str,
    album: &'static str,
    album_artist: &'static str,
    genre: &'static str,
    composer: &'static str,
    year: Option<i32>,
    disc: Option<u32>,
    track: Option<u32>,
    gain: bool,
    ms: u32,
    /// Another number is another sound (see `write_wav_of`).
    period: u32,
}

const TITLES: [&str; 9] = [
    "One",
    "One (Live)",
    "one",
    "밤편지",
    "Café",
    "Cafe\u{301}",
    "Twelve 12\" Mix",
    "",
    "Zweite - Remastered 2009",
];
const ARTISTS: [&str; 9] = [
    "Band",
    "band",
    "가수",
    "\u{1100}\u{1161}\u{1109}\u{116E}",
    "A; B",
    "Band feat. 가수",
    "Beyoncé",
    "",
    "Earth, Wind & Fire",
];
const ALBUMS: [&str; 6] = ["First", "first", "Second", "앨범", "", "Best Of"];
const ALBUM_ARTISTS: [&str; 5] = ["", "", "Band", "Various Artists", "가수"];
const GENRES: [&str; 5] = ["", "Rock", "rock; Indie", "발라드", "Jazz/Rock"];
const COMPOSERS: [&str; 4] = ["", "", "J. S. Bach", "김광석"];
/// (The last one is long enough for a print of its sound to tell it from others.)
const LENGTHS: [u32; 4] = [400, 700, 1000, 10_200];

impl Song {
    fn random(dice: &mut Dice) -> Self {
        Song {
            title: dice.one(&TITLES),
            artist: dice.one(&ARTISTS),
            album: dice.one(&ALBUMS),
            album_artist: dice.one(&ALBUM_ARTISTS),
            genre: dice.one(&GENRES),
            composer: dice.one(&COMPOSERS),
            year: dice.one(&[None, Some(1999), Some(2004), Some(2020)]),
            disc: dice.one(&[None, None, Some(1), Some(2)]),
            track: dice.one(&[None, Some(1), Some(2), Some(3)]),
            gain: dice.chance(20),
            ms: dice.one(&LENGTHS),
            period: 20 + 2 * dice.below(30) as u32,
        }
    }

    /// The same music with one or two of its tags changed.
    fn retagged(&self, dice: &mut Dice) -> Self {
        let mut song = self.clone();
        for _ in 0..1 + dice.below(2) {
            match dice.below(9) {
                0 => song.title = dice.one(&TITLES),
                1 => song.artist = dice.one(&ARTISTS),
                2 => song.album = dice.one(&ALBUMS),
                3 => song.album_artist = dice.one(&ALBUM_ARTISTS),
                4 => song.genre = dice.one(&GENRES),
                5 => song.year = dice.one(&[None, Some(1999), Some(2021)]),
                6 => song.disc = dice.one(&[None, Some(1), Some(2)]),
                7 => song.track = dice.one(&[None, Some(1), Some(4)]),
                _ => song.composer = dice.one(&COMPOSERS),
            }
        }
        song
    }

    /// Writes the song as a WAV file with an ID3 tag.
    fn write(&self, path: &Path) {
        const RATE: u32 = 8000;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let samples = RATE * self.ms / 1000;
        let half = (self.period / 2) as i32;
        let mut data = Vec::with_capacity(samples as usize * 2);
        for i in 0..samples {
            let phase = (i % self.period) as i32;
            let value = ((phase - half).abs() - half / 2) * (16_000 / half);
            data.extend_from_slice(&(value as i16).to_le_bytes());
        }
        let tag = self.tag();
        let mut body = b"WAVEfmt ".to_vec();
        for word in [16u32, 1 | 1 << 16, RATE, RATE * 2, 2 | 16 << 16] {
            body.extend_from_slice(&word.to_le_bytes());
        }
        for (id, chunk) in [(b"data", &data), (b"id3 ", &tag)] {
            body.extend_from_slice(id);
            body.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            body.extend_from_slice(chunk);
            if chunk.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend_from_slice(&body);
        fs::write(path, file).unwrap();
    }

    fn tag(&self) -> Vec<u8> {
        fn length(n: usize) -> [u8; 4] {
            [21, 14, 7, 0].map(|shift| (n >> shift & 0x7F) as u8)
        }
        let number = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
        let texts = [
            (b"TIT2", self.title.to_string()),
            (b"TPE1", self.artist.to_string()),
            (b"TALB", self.album.to_string()),
            (b"TPE2", self.album_artist.to_string()),
            (b"TCON", self.genre.to_string()),
            (b"TCOM", self.composer.to_string()),
            (b"TDRC", number(self.year.map(|year| year as u32))),
            (b"TPOS", number(self.disc)),
            (b"TRCK", number(self.track)),
            (
                b"TXXX",
                match self.gain {
                    true => "REPLAYGAIN_TRACK_GAIN\0-6.50 dB".to_string(),
                    false => String::new(),
                },
            ),
        ];
        let mut frames = Vec::new();
        for (id, text) in texts.iter().filter(|(_, text)| !text.is_empty()) {
            frames.extend_from_slice(*id);
            frames.extend_from_slice(&length(text.len() + 1));
            frames.extend_from_slice(&[0, 0, 3]);
            frames.extend_from_slice(text.as_bytes());
        }
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        tag.extend_from_slice(&length(frames.len()));
        tag.extend_from_slice(&frames);
        tag
    }
}

/// What a file of the music folders is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Content {
    Song(Song),
    /// A CUE sheet: the file it is for, and its tracks (number, title, start in
    /// fifths of a second).
    Sheet(String, Vec<(u32, String, u32)>),
}

/// A name as a file system that keeps neither letter case nor Unicode forms apart
/// compares it.
fn same_name(path: &Path) -> String {
    path.to_string_lossy()
        .nfc()
        .collect::<String>()
        .to_lowercase()
}

/// The files the test put on the disk.
#[derive(Clone, Default)]
struct Disk(BTreeMap<PathBuf, Content>);

impl Disk {
    /// The name a file at `path` has if there is one (perhaps written another way).
    fn there(&self, path: &Path) -> Option<PathBuf> {
        let name = same_name(path);
        self.0
            .keys()
            .find(|known| same_name(known) == name)
            .cloned()
    }

    /// Writes a file, over the one that is there under this name in any spelling. (A Mac
    /// takes the two Unicode forms of a name for one, Windows for two: two files whose
    /// names look the same are not among what is tried here.)
    fn write(&mut self, path: &Path, content: Content) -> PathBuf {
        let path = &self.there(path).unwrap_or_else(|| path.to_path_buf());
        match &content {
            Content::Song(song) => song.write(path),
            Content::Sheet(file, tracks) => {
                let mut text = format!("FILE \"{file}\" WAVE\n");
                for (number, title, start) in tracks {
                    text.push_str(&format!(
                        "TRACK {number:02} AUDIO\nTITLE \"{title}\"\nINDEX 01 00:{:02}:{:02}\n",
                        start / 5,
                        start % 5 * 15
                    ));
                }
                fs::write(path, text).unwrap();
            }
        }
        // (The name the disk has: that of a file that was there, in a folder that was.)
        let path = resolved(path);
        self.0.insert(path.clone(), content);
        path
    }

    fn remove(&mut self, path: &Path) {
        fs::remove_file(path).unwrap();
        self.0.remove(path);
    }

    /// Moves a file or a folder (`to` is not there, or is the same one spelled
    /// another way).
    fn rename(&mut self, from: &Path, to: &Path) {
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        let from = resolved(from);
        move_to(&from, to);
        // (A name that differs in its Unicode form only may be kept as it was, and the
        // folder it is in may be spelled otherwise.)
        let there = resolved(to);
        for (path, content) in std::mem::take(&mut self.0) {
            let path = match path.strip_prefix(&from) {
                Ok(rest) if rest.as_os_str().is_empty() => there.clone(),
                Ok(rest) => there.join(rest),
                Err(_) => path,
            };
            self.0.insert(path, content);
        }
    }

    fn songs(&self) -> Vec<PathBuf> {
        self.0
            .iter()
            .filter(|(_, content)| matches!(content, Content::Song(_)))
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// What the library is to show for the files below `dir`: the path it knows each
    /// song by, with the title and the length.
    fn shown_below(&self, dir: &Path) -> BTreeMap<PathBuf, (Song, String, u64)> {
        let mut shown = BTreeMap::new();
        for (path, content) in &self.0 {
            let Content::Song(song) = content else {
                continue;
            };
            if !path.starts_with(dir) {
                continue;
            }
            let total = u64::from(song.ms);
            let sheet = self.0.iter().find_map(|(sheet, content)| match content {
                Content::Sheet(file, tracks)
                    if sheet.parent() == path.parent()
                        && same_name(&sheet.with_file_name(file)) == same_name(path) =>
                {
                    Some((sheet, tracks))
                }
                _ => None,
            });
            let mut of_sheet = Vec::new();
            if let Some((sheet, tracks)) = sheet {
                for (at, (number, title, start)) in tracks.iter().enumerate() {
                    let start = u64::from(start * 200);
                    let end = tracks
                        .get(at + 1)
                        .map_or(total, |next| u64::from(next.2 * 200).min(total));
                    if start < total {
                        of_sheet.push((
                            sheet.join(format!("{number:02}")),
                            (song.clone(), title.clone(), end - start),
                        ));
                    }
                }
            }
            if of_sheet.is_empty() {
                shown.insert(path.clone(), (song.clone(), song.title.to_string(), total));
            } else {
                shown.extend(of_sheet);
            }
        }
        shown
    }
}

// ---- what the library shows --------------------------------------------------------------

/// Everything the library shows, one line for each thing.
fn picture(library: &Library) -> Vec<String> {
    picture_of(library, true)
}

/// [`picture`], with or without what was measured of whole albums.
fn picture_of(library: &Library, albums_measured: bool) -> Vec<String> {
    let snapshot = library.snapshot();
    let mut lines = Vec::new();
    for root in library.roots() {
        lines.push(format!("folder {root:?}"));
    }
    for track in &snapshot.tracks {
        // (Whether a file was tried and gave nothing to measure is not kept.)
        let mut shown = Track {
            unmeasurable: false,
            ..Track::clone(track)
        };
        if let Some(measured) = shown.measured.as_mut().filter(|_| !albums_measured) {
            (measured.album_gain_db, measured.album_peak) = (None, None);
        }
        lines.push(format!(
            "track {shown:?} corrected {:?} file {:?}",
            library.correction(track.id),
            library.file_text(track.id)
        ));
    }
    for album in snapshot.albums() {
        lines.push(format!("album {album:?}"));
    }
    for artist in snapshot.artists() {
        lines.push(format!("artist {artist:?}"));
    }
    for list in library.playlists() {
        lines.push(format!(
            "playlist {list:?} {:?}",
            library.playlist_items(list.id)
        ));
    }
    lines.push(format!("removed {}", library.removed_count()));
    lines.push(format!("missing {}", library.missing_count()));
    let mut missing: Vec<TrackId> = library.missing_tracks().iter().map(|t| t.id).collect();
    missing.sort_unstable();
    lines.push(format!("missing songs {missing:?}"));
    lines.push(format!("heard lately {:?}", library.recent_plays(1000)));
    for play in library.plays_since(i64::MIN) {
        lines.push(format!("play {play:?}"));
    }
    lines.push(format!("queue {:?}", library.load_queue()));
    let resume: BTreeMap<_, _> = library.resume_points_dated().into_iter().collect();
    lines.push(format!("left off {resume:?}"));
    for query in QUERIES {
        let found: Vec<TrackId> = snapshot
            .search(query)
            .iter()
            .map(|&i| snapshot.tracks[i as usize].id)
            .collect();
        lines.push(format!("search {query}: {found:?}"));
    }
    lines
}

const QUERIES: [&str; 9] = [
    "one",
    "cafe\u{301}",
    "ㅂㅍㅈ",
    "가수",
    "fav:yes",
    "rating:>=3 sort:-rating",
    "plays:>=1 sort:plays",
    "artist:band genre:rock",
    "composer:bach",
];

/// A song in a few words, for a message.
fn brief(track: &Track) -> String {
    let mut path = track.path.components().rev().take(4).collect::<Vec<_>>();
    path.reverse();
    let path: PathBuf = path.into_iter().collect();
    format!(
        "{} {} {:?} there {} heart {} stars {} plays {}",
        track.id,
        path.display(),
        track.title,
        track.available,
        track.favorite,
        track.rating,
        track.play_count
    )
}

/// The lines that are only in one of two pictures.
fn difference(one: &[String], other: &[String]) -> Option<String> {
    if one == other {
        return None;
    }
    let (in_one, in_other): (HashSet<&String>, HashSet<&String>) =
        (one.iter().collect(), other.iter().collect());
    let only = |lines: &'_ [String], others: &HashSet<&String>| -> Vec<String> {
        let own = lines.iter().filter(|line| !others.contains(line));
        own.cloned().collect()
    };
    let (gone, come) = (only(one, &in_other), only(other, &in_one));
    // (Of two long lines that differ in a word, that word and what is around it.)
    let alike = |a: &str, b: &str| a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count();
    let told = |mark: &str, lines: &[String], others: &[String]| -> String {
        lines
            .iter()
            .take(6)
            .map(|line| {
                let same = others.iter().map(|other| alike(line, other)).max();
                let same = same.unwrap_or(0);
                let start: String = line.chars().take(same.min(40)).collect();
                let rest: String = line.chars().skip(same.max(80) - 40).take(300).collect();
                format!("  {mark} {start} … {rest}\n")
            })
            .collect()
    };
    let told = told("-", &gone, &come) + &told("+", &come, &gone);
    Some(if told.is_empty() {
        "the same lines in another order".into()
    } else {
        told
    })
}

/// Copies the database of a library that may be at work on it.
fn copy_database(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    let hold = rusqlite::Connection::open(from.join("library.db")).unwrap();
    hold.busy_timeout(TIMEOUT).unwrap();
    hold.execute_batch("BEGIN IMMEDIATE").unwrap();
    for name in ["library.db", "library.db-wal"] {
        let source = from.join(name);
        if source.exists() {
            fs::copy(source, to.join(name)).unwrap();
        }
    }
    hold.execute_batch("ROLLBACK").unwrap();
}

/// A library of its own on a copy of `env`'s database, over the same music.
fn opened_anew(env: &TestEnv) -> (tempfile::TempDir, Arc<Library>) {
    let dir = tempfile::tempdir().unwrap();
    copy_database(&env.paths().data_dir, &dir.path().join("data"));
    let library = Library::open(LibraryPaths {
        data_dir: dir.path().join("data"),
        cache_dir: dir.path().join("cache"),
    })
    .expect("open the copy")
    .0;
    (dir, library)
}

// ---- what the listener gave --------------------------------------------------------------

/// What the listener gave the songs, and where the songs are.
#[derive(Clone)]
struct Given {
    tracks: BTreeMap<TrackId, Arc<Track>>,
    corrections: HashMap<TrackId, Correction>,
    playlists: Vec<(i64, String, Vec<TrackId>)>,
    plays: Vec<(TrackId, i64, Option<u64>)>,
}

impl Given {
    fn of(library: &Library) -> Self {
        let snapshot = library.snapshot();
        let mut plays = library.plays_since(i64::MIN);
        plays.sort_unstable();
        Given {
            tracks: snapshot
                .tracks
                .iter()
                .map(|t| (t.id, Arc::clone(t)))
                .collect(),
            corrections: snapshot
                .tracks
                .iter()
                .filter_map(|t| Some((t.id, library.correction(t.id)?)))
                .collect(),
            playlists: library
                .playlists()
                .into_iter()
                .map(|list| {
                    let items = library.playlist_items(list.id);
                    let songs = items.iter().map(|item| item.track_id).collect();
                    (list.id, list.name, songs)
                })
                .collect(),
            plays,
        }
    }

    fn listed(&self, id: TrackId) -> bool {
        self.playlists
            .iter()
            .any(|(_, _, songs)| songs.contains(&id))
    }

    fn play_count(&self) -> u64 {
        self.tracks.values().map(|t| u64::from(t.play_count)).sum()
    }
}

// ---- the run -----------------------------------------------------------------------------

struct Run {
    // (Before `env`, whose folder cannot be removed on Windows while the database in it
    // is open.)
    library: Arc<Library>,
    env: TestEnv,
    /// The folder of `env` by its plain path, which files that are opened by
    /// themselves are known by.
    base: PathBuf,
    dice: Dice,
    disk: Disk,
    /// The music folders of the library, with whether each is there now.
    roots: BTreeMap<i64, (PathBuf, bool)>,
    /// What the listener removed from the library, by the path it was known by.
    removed: BTreeSet<PathBuf>,
    /// Files that were opened by themselves, outside every music folder.
    loose: BTreeSet<PathBuf>,
    /// The time songs are played at (each later than the one before).
    clock: i64,
    /// Whether nothing happened to the files since the last scan of everything.
    settled: bool,
    /// Whether CUE sheets come and go (a song a sheet takes the place of goes, and its
    /// marks go to the tracks of the sheet).
    sheets: bool,
    log: Vec<String>,
    seed: u64,
}

impl Drop for Run {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("seed {}, after:\n  {}", self.seed, self.log.join("\n  "));
        }
    }
}

impl Run {
    fn new(seed: u64) -> Self {
        let env = TestEnv::new();
        let base = resolved(env.dir.path());
        let mut disk = Disk::default();
        // (A file that nothing happens to: a folder none of whose known files is found
        // comes into doubt, and keeps all of its songs.)
        for (nth, dir) in ["music", "music/Sub", "other"].into_iter().enumerate() {
            let anchor = Song {
                title: "Anchor",
                artist: "Anchor",
                album: "Anchor",
                period: 80,
                ms: 500 + 10 * nth as u32,
                ..Song::random(&mut Dice::new(1))
            };
            disk.write(&base.join(dir).join("anchor.wav"), Content::Song(anchor));
        }
        let library = env.open();
        let mut run = Run {
            library,
            env,
            base,
            dice: Dice::new(seed),
            disk,
            roots: BTreeMap::new(),
            removed: BTreeSet::new(),
            loose: BTreeSet::new(),
            clock: 1_700_000_000,
            settled: false,
            sheets: true,
            log: Vec::new(),
            seed,
        };
        let music = run.dir("music");
        for _ in 0..4 + run.dice.below(5) {
            run.new_song();
        }
        run.add_root(&music);
        run
    }

    fn told(&mut self, what: impl Into<String>) {
        self.log.push(what.into());
    }

    /// The folder of this name ("music/Sub"), as text also in the system's own form: the
    /// library goes by the text of a path, and "/" would be another one on Windows.
    fn dir(&self, name: &str) -> PathBuf {
        self.base.join(name).components().collect()
    }

    fn add_root(&mut self, path: &Path) {
        self.settled = false;
        let id = self.library.add_folder(path).unwrap();
        wait_scan(&self.library);
        self.roots.insert(id, (path.to_path_buf(), true));
        self.scanned(path);
    }

    /// After one music folder was scanned as a whole, and no other: what was removed
    /// from it and is not there is removed no longer (while the folder is there).
    fn scanned(&mut self, folder: &Path) {
        let there = self.roots.values().any(|(root, on)| *on && root == folder);
        self.removed.retain(|file| {
            !(there && file.starts_with(folder)) || named_so(file) || sheet_there(file)
        });
    }

    /// Whether a file lies in a music folder that is there.
    fn in_library(&self, path: &Path) -> bool {
        self.roots
            .values()
            .any(|(root, there)| *there && path.starts_with(root))
    }

    /// A place for a file, mostly in the music folder.
    fn place(&mut self) -> PathBuf {
        let dir = self.dice.one(&[
            "music",
            "music/A",
            "music/B",
            "music/A/CD1",
            "music/A/CD2",
            "music/가",
            "music/Sub",
            "other",
            "other/A",
        ]);
        let name = self.dice.one(&[
            "01 One.wav",
            "02.wav",
            "밤편지.wav",
            "Café.wav",
            "x.wav",
            "image.wav",
        ]);
        self.dir(dir).join(name)
    }

    /// Whether files can be changed below `path` now (its music folder is not away).
    fn is_there(&self, path: &Path) -> bool {
        self.roots
            .values()
            .all(|(root, there)| *there || !path.starts_with(root))
    }

    fn new_song(&mut self) {
        let (path, song) = (self.place(), Song::random(&mut self.dice));
        if self.is_there(&path) {
            self.told(format!("write {} {song:?}", self.short(&path)));
            self.disk.write(&path, Content::Song(song));
        }
    }

    fn short(&self, path: &Path) -> String {
        path.strip_prefix(&self.base)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    fn some_file(&mut self) -> Option<PathBuf> {
        let files: Vec<PathBuf> = self
            .disk
            .songs()
            .into_iter()
            .filter(|path| !path.ends_with("anchor.wav") && self.is_there(path))
            .collect();
        self.dice.pick(&files).cloned()
    }

    fn some_track(&mut self) -> Option<Arc<Track>> {
        let mut tracks = self.library.snapshot().tracks.clone();
        tracks.retain(|t| t.title != "Anchor");
        tracks.sort_by_key(|t| t.id);
        self.dice.pick(&tracks).cloned()
    }

    fn some_tracks(&mut self) -> Vec<TrackId> {
        let mut some: Vec<TrackId> = (0..1 + self.dice.below(3))
            .filter_map(|_| self.some_track())
            .map(|t| t.id)
            .collect();
        some.dedup();
        some
    }

    /// Something happens to the files.
    fn change_files(&mut self) {
        self.settled = false;
        match self.dice.below(15) {
            0..=2 => self.new_song(),
            3 => {
                if let Some(path) = self.some_file()
                    && let Some(Content::Song(song)) = self.disk.0.get(&path).cloned()
                {
                    let song = song.retagged(&mut self.dice);
                    self.told(format!("retag {} {song:?}", self.short(&path)));
                    self.disk.write(&path, Content::Song(song));
                }
            }
            4 => {
                if let Some(path) = self.some_file() {
                    let song = Song::random(&mut self.dice);
                    self.told(format!("replace {} {song:?}", self.short(&path)));
                    self.disk.write(&path, Content::Song(song));
                }
            }
            5 | 6 => {
                let to = self.place();
                if let Some(from) = self.some_file()
                    && self.disk.there(&to).is_none()
                    && self.is_there(&to)
                {
                    self.told(format!("move {} to {}", self.short(&from), self.short(&to)));
                    self.disk.rename(&from, &to);
                }
            }
            7 => {
                // The same name in other letters, or composed another way.
                if let Some(from) = self.some_file() {
                    let name = from.file_name().unwrap().to_string_lossy().into_owned();
                    let name: String = match self.dice.below(4) {
                        0 => name.to_uppercase(),
                        1 => name.to_lowercase(),
                        2 => name.nfd().collect(),
                        _ => name.nfc().collect(),
                    };
                    let to = from.with_file_name(&name);
                    if to != from {
                        self.told(format!("respell {} as {name:?}", self.short(&from)));
                        self.disk.rename(&from, &to);
                    }
                }
            }
            8 | 9 => {
                let to = self.place();
                if let Some(from) = self.some_file()
                    && self.disk.there(&to).is_none()
                    && self.is_there(&to)
                {
                    self.told(format!("copy {} to {}", self.short(&from), self.short(&to)));
                    let content = self.disk.0[&from].clone();
                    self.disk.write(&to, content);
                }
            }
            10 | 11 => {
                if let Some(path) = self.some_file() {
                    self.told(format!("delete {}", self.short(&path)));
                    self.disk.remove(&path);
                }
            }
            12 => {
                // A folder gets another name, or goes into another folder.
                let from = self
                    .dice
                    .one(&["music/A", "music/B", "music/A/CD1", "music/가"]);
                let to =
                    self.dice
                        .one(&["music/B", "music/C", "music/a", "music/B/CD1", "music/A"]);
                let (from, to) = (self.dir(from), self.dir(to));
                let taken = to.exists() && same_name(&from) != same_name(&to);
                let inside = to.starts_with(&from);
                if from != to && !taken && !inside && from.is_dir() && self.is_there(&from) {
                    self.told(format!(
                        "move folder {} to {}",
                        self.short(&from),
                        self.short(&to)
                    ));
                    self.disk.rename(&from, &to);
                }
            }
            _ if self.sheets => self.change_sheet(),
            _ => self.new_song(),
        }
    }

    fn change_sheet(&mut self) {
        let sheets: Vec<PathBuf> = self
            .disk
            .0
            .iter()
            .filter(|(path, content)| matches!(content, Content::Sheet(..)) && self.is_there(path))
            .map(|(path, _)| path.clone())
            .collect();
        if self.dice.chance(40)
            && let Some(sheet) = self.dice.pick(&sheets).cloned()
        {
            self.told(format!("delete {}", self.short(&sheet)));
            self.disk.remove(&sheet);
            return;
        }
        let Some(audio) = self.some_file() else {
            return;
        };
        let name = audio.file_name().unwrap().to_string_lossy().into_owned();
        let path = self
            .disk
            .there(&audio.with_extension("cue"))
            .unwrap_or_else(|| audio.with_extension("cue"));
        // (One sheet for a file: which of two has it is for the test of the sheets.)
        let other = self.disk.0.iter().any(|(sheet, content)| {
            matches!(content, Content::Sheet(file, _)
                if *sheet != path
                    && sheet.parent() == path.parent()
                    && same_name(Path::new(file)) == same_name(Path::new(&name)))
        });
        if other {
            return;
        }
        let mut start = self.dice.below(2) as u32;
        let mut tracks = Vec::new();
        for number in 1..=1 + self.dice.below(3) as u32 {
            tracks.push((
                number,
                format!("Part {number} {}", self.dice.below(3)),
                start,
            ));
            start += 1 + self.dice.below(3) as u32;
        }
        self.told(format!("sheet {} {tracks:?}", self.short(&path)));
        self.disk.write(&path, Content::Sheet(name, tracks));
    }

    /// The listener does something with the songs, which touches no file: the same with
    /// the same dice on two libraries that hold the same.
    fn give(library: &Library, dice: &mut Dice, clock: &mut i64, among: &[TrackId]) -> String {
        let some = |dice: &mut Dice| -> Vec<TrackId> {
            let mut some: Vec<TrackId> = (0..1 + dice.below(3))
                .filter_map(|_| dice.pick(among).copied())
                .collect();
            some.sort_unstable();
            some.dedup();
            some
        };
        let lists: Vec<i64> = library.playlists().iter().map(|list| list.id).collect();
        match dice.below(14) {
            0 | 1 => {
                let (ids, on) = (some(dice), dice.chance(70));
                library.set_favorite(&ids, on).unwrap();
                format!("favourite {on} {ids:?}")
            }
            2 | 3 => {
                let (ids, stars) = (some(dice), dice.below(6) as u8);
                library.set_rating(&ids, stars).unwrap();
                format!("{stars} stars {ids:?}")
            }
            4..=6 => {
                let Some(id) = dice.pick(among).copied() else {
                    return "nothing to play".into();
                };
                *clock += 1 + dice.below(4) as i64 / 3 * 40_000;
                library.try_record_play(id, *clock).unwrap();
                if dice.chance(50) {
                    library
                        .try_record_listened(id, 100 + dice.below(900) as u64)
                        .unwrap();
                }
                format!("play {id} at {clock}")
            }
            7 => {
                let ids = some(dice);
                let id = library
                    .create_playlist_with(dice.one(&["Mix", "Drive", "가을"]), &ids)
                    .unwrap();
                format!("playlist {id:?} of {ids:?}")
            }
            8 | 9 => {
                let Some(list) = dice.pick(&lists).copied() else {
                    return "no playlist".into();
                };
                let ids = some(dice);
                library.add_to_playlist(list, &ids).unwrap();
                format!("add to playlist {list} {ids:?}")
            }
            10 => {
                let Some(list) = dice.pick(&lists).copied() else {
                    return "no playlist".into();
                };
                let items: Vec<i64> = library
                    .playlist_items(list)
                    .iter()
                    .map(|item| item.item_id)
                    .collect();
                let one: Vec<i64> = dice.pick(&items).copied().into_iter().collect();
                if dice.chance(50) {
                    library.remove_playlist_items(list, &one).unwrap();
                    format!("remove from playlist {list} {one:?}")
                } else {
                    let to = dice.below(items.len() + 1);
                    library.move_playlist_items(list, &one, to).unwrap();
                    format!("move in playlist {list} {one:?} to {to}")
                }
            }
            11 => {
                let ids = some(dice);
                let queue: Vec<(u64, TrackId)> = ids
                    .iter()
                    .enumerate()
                    .map(|(i, id)| (i as u64, *id))
                    .collect();
                assert!(library.save_session(Some(&queue), &[]));
                format!("queue {queue:?}")
            }
            12 => {
                let Some(id) = dice.pick(among).copied() else {
                    return "nothing to leave off".into();
                };
                *clock += 1;
                let at = dice.chance(70).then(|| 100 + dice.below(1000) as u64);
                library.try_set_resume_point(id, at, *clock).unwrap();
                format!("left off {id} at {at:?}")
            }
            _ => {
                let (ids, change) = (some(dice), random_change(dice));
                library.correct(&ids, &change).unwrap();
                format!("correct {ids:?} {change:?}")
            }
        }
    }

    fn among(&self) -> Vec<TrackId> {
        let mut ids: Vec<TrackId> = self
            .library
            .snapshot()
            .tracks
            .iter()
            .filter(|t| t.title != "Anchor")
            .map(|t| t.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    fn step(&mut self) {
        if self.roots.is_empty() {
            self.change_roots();
        }
        match self.dice.below(100) {
            0..=29 => {
                for _ in 0..1 + self.dice.below(3) {
                    self.change_files();
                }
                if self.dice.chance(70) {
                    self.scan();
                }
            }
            30..=64 => {
                let among = self.among();
                let what = Self::give(&self.library, &mut self.dice, &mut self.clock, &among);
                self.told(what);
            }
            65..=79 => self.take_back(),
            80..=83 => self.remove_or_restore(),
            84..=86 => self.open_files(),
            87..=90 => self.change_roots(),
            91..=92 => {
                self.told("measure the loudness");
                self.library.measure_loudness();
                assert!(self.library.wait_for_loudness(TIMEOUT));
            }
            93..=95 => {
                self.told("close and open");
                self.library.shutdown();
                self.library = self.env.open();
            }
            _ => self.scan(),
        }
        self.same_when_opened_anew();
    }

    /// The library in memory is the library on the disk.
    fn same_when_opened_anew(&self) {
        let (_dir, anew) = opened_anew(&self.env);
        if let Some(difference) = difference(&picture(&self.library), &picture(&anew)) {
            panic!("opened anew, the library shows something else (+):\n{difference}");
        }
    }

    /// A scan of everything, or of the folders in which something is.
    fn scan(&mut self) {
        let before = Given::of(&self.library);
        if self.dice.chance(30) {
            let mut dirs: Vec<PathBuf> = ["music", "music/A", "music/B", "music/가", "other"]
                .iter()
                .map(|dir| self.dir(dir))
                .filter(|dir| self.in_library(dir))
                .collect();
            dirs.retain(|_| self.dice.chance(60));
            self.told(format!("scan {dirs:?}"));
            self.library.debug_rescan_dirs(&dirs);
            wait_scan(&self.library);
            self.nothing_lost(&before);
            return;
        }
        self.scan_all();
    }

    /// After a scan: a file opened by itself is one of its music folder's from when
    /// there is one, and none of the library's once it went.
    fn forget_opened_files(&mut self) {
        let roots: Vec<PathBuf> = self.roots.values().map(|(root, _)| root.clone()).collect();
        let snapshot = self.library.snapshot();
        let known: HashSet<String> = snapshot.tracks.iter().map(|t| same_name(&t.path)).collect();
        self.loose.retain(|file| {
            (file.is_file() || known.contains(&same_name(file)))
                && !roots.iter().any(|root| file.starts_with(root))
        });
    }

    /// The scan that the library asks for itself where it finds that a file is not as
    /// it knows it.
    fn scan_it_asked_for(&mut self, before: &Given) {
        self.told("  not done; a scan was asked for");
        wait_scan(&self.library);
        self.nothing_lost(before);
        self.forget_opened_files();
    }

    fn scan_all(&mut self) {
        let before = Given::of(&self.library);
        self.told("scan");
        rescan(&self.library);
        self.nothing_lost(&before);
        self.forget_opened_files();
        self.library_is_the_files();
        let (reads, shown) = (self.library.debug_tag_reads(), picture(&self.library));
        rescan(&self.library);
        assert_eq!(
            self.library.debug_tag_reads(),
            reads,
            "a scan with nothing new reads a file"
        );
        let without_dates = |lines: Vec<String>| -> Vec<String> {
            // (When a folder was scanned last does change.)
            lines
                .into_iter()
                .filter(|line| !line.starts_with("folder"))
                .collect()
        };
        if let Some(difference) = difference(
            &without_dates(shown),
            &without_dates(picture(&self.library)),
        ) {
            panic!("a scan with nothing new changes the library (+):\n{difference}");
        }
        self.settled = true;
    }

    /// What the files of the music folders that are there give.
    fn expected(&self) -> BTreeMap<PathBuf, (Song, String, u64)> {
        let mut expected = BTreeMap::new();
        for (root, there) in self.roots.values() {
            if *there {
                expected.extend(self.disk.shown_below(root));
            }
        }
        for file in &self.loose {
            // (A name in the other Unicode form still names the file on a Mac's disk, and
            // not on that of Windows, where the file is another one from then on.)
            if file.is_file()
                && let Some(file) = self.disk.there(file)
                && let Some(Content::Song(song)) = self.disk.0.get(&file)
                && !self.in_library(&file)
            {
                let shown = (song.clone(), song.title.to_string(), u64::from(song.ms));
                expected.insert(file.clone(), shown);
            }
        }
        expected
    }

    /// After a scan of everything: the songs that can be played are the files that are
    /// there, each once and as its file says; others are kept only where the listener
    /// holds on to them, or their folder is away.
    fn library_is_the_files(&mut self) {
        let away: Vec<PathBuf> = self
            .roots
            .values()
            .filter(|(_, there)| !there)
            .map(|(root, _)| root.clone())
            .collect();
        // What was removed is passed by for as long as its file is there, under that
        // very name.
        self.removed.retain(|file| {
            named_so(file) || sheet_there(file) || away.iter().any(|root| file.starts_with(root))
        });
        let mut expected = self.expected();
        expected.retain(|path, _| !self.removed.contains(path));
        let given = Given::of(&self.library);
        let mut seen = BTreeSet::new();
        for track in given.tracks.values() {
            assert!(
                seen.insert(track.path.clone()),
                "two songs of one file: {}",
                brief(track)
            );
            if !track.available {
                assert!(
                    !expected.contains_key(&track.path),
                    "its file is there: {}",
                    brief(track)
                );
                let held = track.favorite
                    || track.rating > 0
                    || track.play_count > 0
                    || given.listed(track.id);
                // (The last file of a folder of its own may be on a drive that is not
                // plugged in: its folder lists nothing then either.)
                let folder = track.path.parent().and_then(|dir| fs::read_dir(dir).ok());
                let last = track.root_id.is_none() && folder.is_none_or(|mut d| d.next().is_none());
                assert!(
                    held || last || away.iter().any(|root| track.path.starts_with(root)),
                    "kept, and nothing holds on to it: {}",
                    brief(track)
                );
                continue;
            }
            // (A file of no music folder keeps the name it was opened under, for as long
            // as that names it.)
            let path = match self.in_library(&track.path) {
                true => Some(track.path.clone()),
                false => expected
                    .keys()
                    .find(|path| same_name(path) == same_name(&track.path))
                    .cloned(),
            };
            let Some((song, title, ms)) = path.and_then(|path| expected.remove(&path)) else {
                panic!("no such file: {}", brief(track));
            };
            let text = self.library.file_text(track.id);
            let (said_title, said_artist, said_album, year) = match &text {
                Some(text) => (&text.title, &text.artist, &text.album, text.year),
                None => (&track.title, &track.artist, &track.album, track.year),
            };
            let of_sheet = track.path.extension().is_none();
            if !title.is_empty() {
                assert_eq!(*said_title, title, "another title: {}", brief(track));
            }
            assert_eq!(track.duration_ms, ms, "another length: {}", brief(track));
            if !of_sheet {
                assert_eq!(
                    *said_artist,
                    song.artist,
                    "another artist: {}",
                    brief(track)
                );
                assert_eq!(*said_album, song.album, "another album: {}", brief(track));
                assert_eq!(year, song.year, "another year: {}", brief(track));
            }
        }
        assert!(
            expected.is_empty(),
            "files that are not in the library: {:?}",
            expected.keys().collect::<Vec<_>>()
        );
    }

    /// What the listener gave the songs before a scan (`before`) is there after it.
    fn nothing_lost(&self, before: &Given) {
        let after = Given::of(&self.library);
        let expected = self.expected();
        let mut plays_gone = 0;
        let mut gone: HashSet<TrackId> = HashSet::new();
        // The tracks of a sheet that took the place of the file they are cut from: they
        // have its heart, its stars and its places in playlists; its plays were of none
        // of them, and go.
        let mut heirs: HashMap<TrackId, Vec<TrackId>> = HashMap::new();
        for (id, was) in &before.tracks {
            let into = self.library.merged_into(*id);
            if !after.tracks.contains_key(id)
                && !into.is_some_and(|into| after.tracks.contains_key(&into))
            {
                // (Or of the file of a copy that it had taken over first.)
                let taken = before.tracks.iter().find(|(other, copy)| {
                    self.library.merged_into(**other) == Some(*id) && copy.path.is_file()
                });
                // (Or it was found again in a file, and the sheet of that one was read
                // in the next folder.)
                let found_in = into.and_then(|into| before.tracks.get(&into));
                let file = (taken.map(|(_, copy)| &copy.path))
                    .or(found_in.map(|file| &file.path))
                    .unwrap_or(&was.path);
                let sheet = file.with_extension("cue");
                let sheet = self.disk.there(&sheet).unwrap_or(sheet);
                let mut of_sheet: Vec<&Arc<Track>> = after
                    .tracks
                    .values()
                    .filter(|t| t.available && t.path.parent() == Some(&sheet))
                    .collect();
                of_sheet.sort_by(|a, b| a.path.cmp(&b.path));
                let covered = !expected.contains_key(file) && file.is_file();
                if covered && !of_sheet.is_empty() {
                    for heir in &of_sheet {
                        assert!(
                            heir.favorite || !was.favorite,
                            "a heart is lost: {}",
                            brief(was)
                        );
                        assert!(
                            heir.rating > 0 || was.rating == 0,
                            "stars lost: {}",
                            brief(was)
                        );
                    }
                    plays_gone += u64::from(was.play_count);
                    gone.insert(*id);
                    heirs.insert(*id, of_sheet.iter().map(|t| t.id).collect());
                    continue;
                }
            }
            let now = match after.tracks.get(id) {
                Some(now) => now,
                None => match self.library.merged_into(*id) {
                    Some(into) => after
                        .tracks
                        .get(&into)
                        .unwrap_or_else(|| panic!("merged into nothing: {}", brief(was))),
                    None => {
                        assert!(
                            !(was.favorite || was.rating > 0 || before.listed(*id)),
                            "a song the listener holds on to is gone: {}",
                            brief(was)
                        );
                        assert!(
                            !expected.contains_key(&was.path),
                            "a song is gone whose file is there: {}",
                            brief(was)
                        );
                        plays_gone += u64::from(was.play_count);
                        gone.insert(*id);
                        continue;
                    }
                },
            };
            assert!(
                now.favorite || !was.favorite,
                "a heart is lost: {}",
                brief(was)
            );
            assert!(
                was.rating == 0 || now.rating > 0,
                "stars are lost: {}\nnow {}",
                brief(was),
                brief(now)
            );
            if now.id == was.id {
                assert!(
                    was.rating == 0 || now.rating == was.rating,
                    "other stars: {}\nnow {}",
                    brief(was),
                    brief(now)
                );
                // What was corrected is still shown.
                if let Some(correction) = before.corrections.get(id) {
                    for (corrected, shown) in [
                        (&correction.title, &now.title),
                        (&correction.artist, &now.artist),
                        (&correction.album, &now.album),
                        (&correction.album_artist, &now.album_artist),
                        (&correction.genre, &now.genre),
                    ] {
                        if let Some(corrected) = corrected {
                            assert_eq!(corrected, shown, "a correction is lost: {}", brief(was));
                        }
                    }
                    assert!(correction.year.is_none_or(|year| year == now.year));
                    assert!(correction.disc.is_none_or(|disc| disc == now.disc_no));
                    assert!(correction.track.is_none_or(|number| number == now.track_no));
                }
            }
            assert!(
                now.play_count >= was.play_count,
                "plays are lost: {}",
                brief(was)
            );
            assert!(now.last_played_at >= was.last_played_at);
        }
        assert_eq!(
            after.play_count(),
            before.play_count() - plays_gone,
            "plays came or went"
        );
        let into = |id: TrackId| {
            if after.tracks.contains_key(&id) {
                id
            } else {
                self.library.merged_into(id).unwrap_or(id)
            }
        };
        let mut plays: Vec<_> = before
            .plays
            .iter()
            .filter(|(id, _, _)| !gone.contains(id))
            .map(|(id, at, listened)| (into(*id), *at, *listened))
            .collect();
        plays.sort_unstable();
        assert_eq!(after.plays, plays, "the history changed");
        let lists: Vec<_> = before
            .playlists
            .iter()
            .map(|(id, name, songs)| {
                let songs: Vec<TrackId> = songs
                    .iter()
                    .flat_map(|song| match heirs.get(song) {
                        Some(heirs) => heirs.clone(),
                        None => vec![into(*song)],
                    })
                    .collect();
                (*id, name.clone(), songs)
            })
            .collect();
        assert_eq!(after.playlists, lists, "the playlists changed");
    }

    /// Something is done and taken back, with other things done in between: the library
    /// is then what it is where only those other things were done.
    fn take_back(&mut self) {
        let (_dir, twin) = opened_anew(&self.env);
        let songs_before: Vec<TrackId> = Given::of(&twin).tracks.into_keys().collect();
        enum Done {
            Corrected(Corrected),
            Linked(Box<Relinked>),
            List(i64, Vec<TrackId>),
        }
        let done = match self.dice.below(10) {
            0..=4 => {
                let (ids, change) = (self.some_tracks(), random_change(&mut self.dice));
                self.told(format!("to be taken back: correct {ids:?} {change:?}"));
                Done::Corrected(self.library.correct(&ids, &change).unwrap())
            }
            5 | 6 => {
                let copies: Vec<(TrackId, TrackId)> = self
                    .library
                    .duplicate_groups(None)
                    .groups
                    .iter()
                    .flat_map(|group| {
                        let first = group.songs[0].0.id;
                        group.songs[1..]
                            .iter()
                            .map(move |(song, _)| (song.id, first))
                    })
                    .collect();
                let Some((mut gone, mut keep)) = self.dice.pick(&copies).copied() else {
                    return;
                };
                if self.dice.chance(50) {
                    (gone, keep) = (keep, gone);
                }
                self.told(format!("to be taken back: fold {gone} into {keep}"));
                let before = Given::of(&self.library);
                match self.library.fold_copy(gone, keep) {
                    Ok(linked) => Done::Linked(Box::new(linked)),
                    // (The file of the one that stays is gone.)
                    Err(_) => return self.scan_it_asked_for(&before),
                }
            }
            7 | 8 => {
                let mut missing = self.library.missing_tracks();
                missing.sort_by_key(|t| t.id);
                let Some(gone) = self.dice.pick(&missing).map(|t| t.id) else {
                    return;
                };
                let likely: Vec<TrackId> = self
                    .library
                    .relink_candidates(gone)
                    .iter()
                    .map(|candidate| candidate.track.id)
                    .collect();
                let to = match self.dice.pick(&likely).copied() {
                    Some(likely) if self.dice.chance(60) => likely,
                    _ => match self.some_track() {
                        Some(track) => track.id,
                        None => return,
                    },
                };
                self.told(format!("to be taken back: link {gone} to {to}"));
                let before = Given::of(&self.library);
                match self.library.link_missing(gone, to) {
                    Ok(linked) => Done::Linked(Box::new(linked)),
                    Err(_) => return self.scan_it_asked_for(&before),
                }
            }
            _ => {
                let lists = self.library.playlists();
                let Some(list) = self.dice.pick(&lists).map(|list| list.id) else {
                    return;
                };
                let items = self.library.playlist_items(list);
                let songs: Vec<TrackId> = items.iter().map(|item| item.track_id).collect();
                let some: Vec<i64> = items
                    .iter()
                    .filter(|_| self.dice.chance(40))
                    .map(|item| item.item_id)
                    .collect();
                self.told(format!(
                    "to be taken back: remove from list {list} {some:?}"
                ));
                self.library.remove_playlist_items(list, &some).unwrap();
                Done::List(list, songs)
            }
        };
        self.same_when_opened_anew();
        // (Not with the songs it was done to: what is done to them since stays, or
        // cannot be told from what was taken back.)
        let touched: Vec<TrackId> = match &done {
            Done::Corrected(corrected) => corrected.before.iter().map(|(id, _)| *id).collect(),
            Done::Linked(linked) => vec![linked.gone, linked.kept],
            Done::List(..) => Vec::new(),
        };
        let mut among = self.among();
        among.retain(|id| !touched.contains(id));
        let lists = matches!(done, Done::List(..));
        for _ in 0..self.dice.below(4) {
            let mut dice = self.dice.clone();
            let mut clock = self.clock;
            // (Nothing done to the list that is given back its songs.)
            if lists && matches!(dice.clone().below(14), 7..=10) {
                self.dice.next();
                continue;
            }
            Self::give(&twin, &mut dice, &mut clock, &among);
            let what = Self::give(&self.library, &mut self.dice, &mut self.clock, &among);
            self.told(format!("  meanwhile: {what}"));
        }
        // (A missing song that is in no list any more goes with a scan.)
        let held = match &done {
            Done::List(_, songs) => songs
                .iter()
                .all(|id| self.library.track(*id).is_some_and(|song| song.available)),
            _ => true,
        };
        if self.settled && held && self.dice.chance(30) {
            self.told("  meanwhile: scan");
            // (What came lately is remembered by the one that was not opened anew.)
            self.library.debug_forget_recently_added();
            rescan(&self.library);
            rescan(&twin);
        }
        self.told("take it back");
        match &done {
            Done::Corrected(corrected) => {
                self.library.restore_corrections(corrected).unwrap();
            }
            Done::Linked(linked) => self.library.unlink(linked).unwrap(),
            Done::List(list, songs) => self.library.replace_playlist_items(*list, songs).unwrap(),
        }
        self.same_when_opened_anew();
        let plain = |library: &Library| -> Vec<String> {
            // (An album that songs came to or left is to be measured again.)
            let mut lines = picture_of(library, false);
            lines.retain(|line| {
                !line.starts_with("folder")
                    && !line.starts_with("playlist")
                    && !line.starts_with("queue")
            });
            for (id, name, songs) in Given::of(library).playlists {
                lines.push(format!("list {id} {name} {songs:?}"));
            }
            lines
        };
        // (Songs that went, and the files they went to: a scan meanwhile may have joined
        // some in the one library and not in the other. The one has two that were joined
        // by hand as one song, which settles or hides what is a song and its file, or
        // two alike and one file, in the other. Apart as was asked, the next scan has its
        // say; no song is gone for it.)
        let joined = |library: &Library| -> Vec<TrackId> {
            let joined = |id: &TrackId| library.merged_into(*id).is_some();
            songs_before.iter().copied().filter(joined).collect()
        };
        if matches!(done, Done::Linked(_)) && joined(&twin) != joined(&self.library) {
            rescan(&self.library);
            for id in songs_before {
                let now = self.library.merged_into(id).unwrap_or(id);
                assert!(self.library.track(now).is_some(), "song {id} is gone");
            }
            return self.same_when_opened_anew();
        }
        if let Some(difference) = difference(&plain(&twin), &plain(&self.library)) {
            panic!("taken back, the library is not what it was (+):\n{difference}");
        }
    }

    fn remove_or_restore(&mut self) {
        if self.dice.chance(35) {
            self.told("restore what was removed");
            self.settled = false;
            self.library.restore_removed();
            wait_scan(&self.library);
            self.removed.clear();
            return;
        }
        let ids = self.some_tracks();
        let paths: Vec<PathBuf> = ids
            .iter()
            .filter_map(|id| self.library.track(*id))
            .map(|t| t.path.clone())
            .collect();
        // (Where a missing song goes, the library looks at its folder again.)
        let snapshot = self.library.snapshot();
        let looked_at: Vec<PathBuf> = snapshot
            .tracks
            .iter()
            .filter(|t| ids.contains(&t.id) && !t.available)
            .filter_map(|t| Some(self.roots.get(&t.root_id?)?.0.clone()))
            .collect();
        self.told(format!("remove {ids:?} {paths:?}"));
        self.library.remove_tracks(&ids).unwrap();
        // (By name: the library knows a file by the spelling it had when it came.)
        let names: HashSet<String> = paths.iter().map(|path| same_name(path)).collect();
        self.loose.retain(|file| !names.contains(&same_name(file)));
        self.removed.extend(paths);
        for id in ids {
            assert!(self.library.track(id).is_none());
        }
        if !looked_at.is_empty() {
            let before = Given::of(&self.library);
            self.told("  a scan was asked for");
            wait_scan(&self.library);
            self.nothing_lost(&before);
            self.forget_opened_files();
        }
        for root in looked_at {
            self.scanned(&root);
        }
    }

    fn open_files(&mut self) {
        let mut files: Vec<PathBuf> = (0..1 + self.dice.below(3))
            .filter_map(|_| self.some_file())
            .collect();
        files.sort();
        files.dedup();
        // (Those of a sheet stand for the sheet's tracks: for the test of the sheets.)
        files.retain(|file| {
            let shown = self.disk.shown_below(file.parent().unwrap());
            shown.contains_key(file)
        });
        self.told(format!("open {files:?}"));
        let before = Given::of(&self.library);
        let ids = self.library.import_files(&files);
        assert_eq!(ids.len(), files.len(), "each file is a song");
        for (id, file) in ids.iter().zip(&files) {
            let track = self.library.track(*id).expect("a song that was opened");
            assert!(track.available);
            // (Known by the name it had at the last scan, where that names it still.)
            assert_eq!(same_name(&track.path), same_name(file));
        }
        for file in files {
            self.removed.remove(&file);
            if !self.in_library(&file) {
                self.loose.insert(file);
            }
        }
        self.nothing_lost(&before);
    }

    fn change_roots(&mut self) {
        if self.roots.is_empty() {
            self.told("add folder music");
            self.add_root(&self.dir("music"));
            return;
        }
        let away: Vec<i64> = self
            .roots
            .iter()
            .filter(|(_, (_, there))| !there)
            .map(|(id, _)| *id)
            .collect();
        if let Some(&id) = away.first() {
            // The drive is back.
            let root = self.roots[&id].0.clone();
            self.told(format!("{} is back", self.short(&root)));
            move_to(root.with_extension("away"), &root);
            for (path, there) in self.roots.values_mut() {
                *there |= path.starts_with(&root);
            }
            self.scan_all();
            return;
        }
        let (music, sub, other) = (self.dir("music"), self.dir("music/Sub"), self.dir("other"));
        let has = |run: &Run, path: &Path| {
            run.roots
                .iter()
                .find(|(_, (root, _))| root == path)
                .map(|(id, _)| *id)
        };
        match self.dice.below(6) {
            0 | 1 => {
                let folder = self.dice.pick(&[music, other]).cloned().unwrap();
                if has(self, &folder).is_some() {
                    self.told(format!("{} is away", self.short(&folder)));
                    move_to(&folder, folder.with_extension("away"));
                    for (path, there) in self.roots.values_mut() {
                        *there &= !path.starts_with(&folder);
                    }
                    let before = Given::of(&self.library);
                    rescan(&self.library);
                    self.nothing_lost(&before);
                    let after = Given::of(&self.library);
                    assert!(
                        after
                            .tracks
                            .values()
                            .all(|t| !t.available || !t.path.starts_with(&folder))
                    );
                }
            }
            n => {
                let folder = [&other, &other, &sub, &music][n - 2].clone();
                if let Some(id) = has(self, &folder) {
                    self.remove_root(id);
                    return;
                }
                // (No folder that lies in another one of the library, or holds one.)
                let nested = self
                    .roots
                    .values()
                    .any(|(root, _)| root.starts_with(&folder) || folder.starts_with(root));
                if nested {
                    assert!(self.library.add_folder(&folder).is_err());
                    return;
                }
                self.told(format!("add folder {}", self.short(&folder)));
                let before = Given::of(&self.library);
                self.add_root(&folder);
                self.nothing_lost(&before);
            }
        }
    }

    /// A music folder leaves the library, and its songs with it; those that another
    /// folder has as well hand on what was done with them.
    fn remove_root(&mut self, id: i64) {
        let (folder, _) = self.roots.remove(&id).unwrap();
        self.settled = false;
        self.told(format!("remove folder {}", self.short(&folder)));
        let before = Given::of(&self.library);
        self.library.remove_folder(id).unwrap();
        wait_scan(&self.library);
        let after = Given::of(&self.library);
        self.removed.retain(|file| !file.starts_with(&folder));
        // (A file that was opened by itself was one of the folder's.)
        self.loose.retain(|file| !file.starts_with(&folder));
        for (id, was) in &before.tracks {
            if after.tracks.contains_key(id) || was.path.starts_with(&folder) {
                continue;
            }
            assert!(
                self.library.merged_into(*id).is_some(),
                "a song of another folder is gone: {}",
                brief(was)
            );
        }
    }
}

/// Whether the disk has a file of this very name (not one that merely answers to it,
/// where the disk does not tell the letters' cases apart).
fn named_so(file: &Path) -> bool {
    try_resolved(file).is_ok_and(|real| real == file)
}

/// Whether the sheet a song is of is there (`file`: the path such a song has).
fn sheet_there(file: &Path) -> bool {
    file.parent()
        .is_some_and(|sheet| sheet.is_file() && named_so(sheet))
}

fn random_change(dice: &mut Dice) -> Change {
    fn text(dice: &mut Dice, of: &[&str]) -> FieldChange<String> {
        match dice.below(6) {
            0 => FieldChange::Set(dice.one(of).to_string()),
            1 => FieldChange::FromFile,
            _ => FieldChange::Keep,
        }
    }
    fn number<T: Copy>(dice: &mut Dice, of: &[T]) -> FieldChange<Option<T>> {
        match dice.below(8) {
            0 => FieldChange::Set(Some(dice.one(of))),
            1 => FieldChange::Set(None),
            2 => FieldChange::FromFile,
            _ => FieldChange::Keep,
        }
    }
    Change {
        title: text(dice, &["One", "Right", "밤편지"]),
        artist: text(dice, &["Band", "A; B", "가수"]),
        album: text(dice, &["First", "Second", "Right", ""]),
        album_artist: text(dice, &["Band", "", "Various Artists"]),
        genre: text(dice, &["Rock", "Jazz", ""]),
        year: number(dice, &[1999, 2004]),
        disc: number(dice, &[1, 2]),
        track: number(dice, &[1, 2, 7]),
    }
}

/// A library that anything happens to, in any order.
#[test]
fn whatever_happens_the_library_is_what_its_files_and_its_listener_say() {
    for seed in seeds(3) {
        let mut run = Run::new(seed);
        for _ in 0..40 {
            run.step();
        }
    }
}

// ---- to another library, and back ----------------------------------------------------------

/// What the library's data file carries of one song.
type Marks = (bool, u8, u32, Option<i64>, i64, Correction, Option<u64>);

/// Of every song in one of `roots` (each with the name it is told by), by that name and
/// its place below: what a data file carries, the plays and the lists too.
#[derive(Debug, PartialEq)]
struct Carried {
    songs: BTreeMap<String, Marks>,
    plays: Vec<(String, i64, Option<u64>)>,
    lists: Vec<(String, Vec<String>)>,
}

impl Carried {
    fn of(library: &Library, roots: &[(PathBuf, String)]) -> Self {
        let given = Given::of(library);
        let name = |id: &TrackId| -> Option<String> {
            let track = given.tracks.get(id)?;
            roots.iter().find_map(|(root, name)| {
                let below = track.path.strip_prefix(root).ok()?;
                let below = same_name(below).replace(std::path::MAIN_SEPARATOR, "/");
                Some(format!("{name}/{below}"))
            })
        };
        let songs = given.tracks.iter().filter_map(|(id, track)| {
            let marks = (
                track.favorite,
                track.rating,
                track.play_count,
                track.last_played_at,
                track.added_at,
                library.correction(*id).unwrap_or_default(),
                place_in(library, track),
            );
            Some((name(id)?, marks))
        });
        let mut plays: Vec<_> = given
            .plays
            .iter()
            .filter_map(|(id, at, listened)| Some((name(id)?, *at, *listened)))
            .collect();
        plays.sort();
        let mut lists: Vec<_> = given
            .playlists
            .iter()
            .map(|(_, title, songs)| (title.clone(), songs.iter().filter_map(name).collect()))
            .collect();
        lists.sort();
        Carried {
            songs: songs.collect(),
            plays,
            lists,
        }
    }
}

/// Where a song was left off; not a place beyond its end, which is not carried (the
/// steps of a run leave songs off anywhere).
fn place_in(library: &Library, track: &Track) -> Option<u64> {
    (library.resume_point(track.id)).filter(|at| *at < track.duration_ms)
}

fn copy_folder(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A copy of the database (see `library::restore`): taken in at once it changes nothing;
/// after everything the listener gave was taken back, and files were moved, it brings
/// all of it back, to the same songs.
#[test]
fn a_copy_of_the_library_brings_back_what_the_listener_gave() {
    for seed in seeds(2) {
        let mut run = Run::new(seed.wrapping_add(2 << 32));
        for _ in 0..25 {
            run.step();
        }
        run.scan_all();
        let library = run.library.clone();
        let ids: Vec<TrackId> = library.snapshot().tracks.iter().map(|t| t.id).collect();
        for (nth, id) in ids.iter().enumerate().filter(|(nth, _)| nth % 3 == 0) {
            let at = 1_600_000_000 + nth as i64;
            library.try_set_resume_point(*id, Some(3), at).unwrap();
        }
        let backup = library.back_up(1_790_000_000, &[]).unwrap();
        let before = picture(&library);
        library.bring_back(&backup).unwrap();
        if let Some(difference) = difference(&before, &picture(&library)) {
            panic!("a copy that was just made changes the library (+):\n{difference}");
        }

        type Kept = (bool, u8, u32, Option<i64>, i64, String, Option<u64>);
        let kept = || -> BTreeMap<TrackId, Kept> {
            let snapshot = library.snapshot();
            let of = |t: &Arc<Track>| {
                (
                    t.favorite,
                    t.rating,
                    t.play_count,
                    t.last_played_at,
                    t.added_at,
                    format!("{:?}", library.correction(t.id)),
                    place_in(&library, t),
                )
            };
            snapshot.tracks.iter().map(|t| (t.id, of(t))).collect()
        };
        let lists = || -> Vec<(String, Vec<TrackId>)> {
            let items = |id| library.playlist_items(id);
            let mut lists: Vec<_> = (library.playlists().iter())
                .map(|list| {
                    let songs = items(list.id).iter().map(|item| item.track_id).collect();
                    (list.name.clone(), songs)
                })
                .collect();
            lists.sort();
            lists.dedup();
            lists
        };
        let (was, lists_were) = (kept(), lists());
        let places = library.resume_points_dated();
        library.set_favorite(&ids, false).unwrap();
        library.set_rating(&ids, 0).unwrap();
        for id in &ids {
            library.set_resume_point(*id, None);
            let given = library.correction(*id).unwrap_or_default();
            let back = Corrected {
                before: vec![(*id, Correction::default())],
                album_key: None,
                album_keys_changed: Vec::new(),
            };
            if !given.is_empty() {
                library.restore_corrections(&back).unwrap();
            }
        }
        for list in library.playlists() {
            library.delete_playlist(list.id).unwrap();
        }
        let result = library.bring_back(&backup).unwrap();
        assert_eq!((result.unmatched, result.ambiguous), (0, 0));
        // (A place from before the song was last played is not brought back: it was
        // heard since, as far as can be told.)
        let mut expected = was.clone();
        for (id, kept) in &mut expected {
            let saved = places.get(id).map(|(_, saved_at)| *saved_at);
            if kept
                .3
                .zip(saved)
                .is_some_and(|(played, saved)| played > saved)
            {
                kept.6 = None;
            }
        }
        assert_eq!(kept(), expected);
        assert_eq!(lists(), lists_were);
        run.told("all of it came back");
    }
}

/// The library's own data, written to a file and taken in by the library itself (nothing
/// changes), by a new library over the same files, and by one over a copy of them in
/// another place, where the music folders may have other names: hearts, stars, plays and
/// lists are the same there, and taking the file in again changes nothing more.
#[test]
fn what_the_listener_gave_goes_to_another_library_and_stays_as_it_was() {
    for seed in seeds(2) {
        let mut run = Run::new(seed.wrapping_add(1 << 32));
        for _ in 0..20 {
            run.step();
        }
        run.scan_all();
        let file = run.env.dir.path().join("data.json");
        run.library.export_data(&file, &[]).unwrap();
        let before = picture(&run.library);
        run.library.import_data(&file).unwrap();
        if let Some(difference) = difference(&before, &picture(&run.library)) {
            panic!("a library's own data changes it (+):\n{difference}");
        }

        // (Songs without a file, and those of no music folder, are not in the others.)
        let roots: Vec<PathBuf> = run
            .roots
            .values()
            .filter(|(_, there)| *there)
            .map(|(root, _)| root.clone())
            .collect();
        let snapshot = run.library.snapshot();
        let not_there: Vec<TrackId> = snapshot
            .tracks
            .iter()
            .filter(|t| !t.available || !run.in_library(&t.path))
            .map(|t| t.id)
            .collect();
        run.library.remove_tracks(&not_there).unwrap();
        wait_scan(&run.library);
        run.library.export_data(&file, &[]).unwrap();
        let elsewhere = resolved(run.env.dir.path()).join("elsewhere");
        for (place, renamed) in [(None, false), (Some("same"), false), (Some("other"), true)] {
            run.told(format!("the data goes to another library: {place:?}"));
            let env = TestEnv::new();
            let library = env.open();
            let mut theirs = Vec::new();
            let mut ours = Vec::new();
            for root in &roots {
                let name = root.file_name().unwrap().to_str().unwrap().to_string();
                let there = match place {
                    None => root.clone(),
                    Some(place) => {
                        let own = if renamed {
                            format!("{name} 2")
                        } else {
                            name.clone()
                        };
                        let there = elsewhere.join(place).join(own);
                        copy_folder(root, &there);
                        there
                    }
                };
                library.add_folder(&there).unwrap();
                wait_scan(&library);
                theirs.push((there, name.clone()));
                ours.push((root.clone(), name));
            }
            let first = library.import_data(&file).unwrap();
            let after = picture(&library);
            let second = library.import_data(&file).unwrap();
            assert_eq!((second.matched, second.playlists), (first.matched, 0));
            if let Some(difference) = difference(&after, &picture(&library)) {
                panic!("the same data taken in again changes the library (+):\n{difference}");
            }
            let (was, mut is) = (
                Carried::of(&run.library, &ours),
                Carried::of(&library, &theirs),
            );
            if renamed {
                // A song is found by its place below the folder, where that is the
                // place of one song only (nor the end of another's: the folder may
                // lie deeper there), and never by the name of the file alone.
                let below = |name: &str| format!("/{}", name.split_once('/').unwrap().1);
                let alike = |one: &str, other: &str| {
                    let (one, other) = (below(one), below(other));
                    one.ends_with(&other) || other.ends_with(&one)
                };
                for (name, marks) in &was.songs {
                    let others = was.songs.keys().chain(is.songs.keys());
                    let folder_too = below(name).matches('/').count() > 1;
                    if folder_too && others.filter(|other| alike(name, other)).count() == 2 {
                        assert_eq!(is.songs.get(name), Some(marks), "{name}");
                    }
                }
                continue;
            }
            assert_eq!(first.matched, was.songs.len());
            assert_eq!((first.unmatched, first.ambiguous), (0, 0));
            // (What was removed from the library is a song of the others.)
            is.songs.retain(|name, _| was.songs.contains_key(name));
            assert_eq!(was.songs, is.songs);
            assert_eq!(was.plays, is.plays);
            let mut lists = was.lists.clone();
            lists.dedup();
            assert_eq!(lists.len(), is.lists.len(), "{lists:?}, {:?}", is.lists);
            for (title, songs) in &lists {
                assert!(
                    is.lists
                        .iter()
                        .any(|(other, theirs)| other.starts_with(title.as_str()) && theirs == songs),
                    "no list {title} of {songs:?} in {:?}",
                    is.lists
                );
            }
        }
    }
}

/// Every playlist written as a file and read again is the same list of songs, those
/// whose file is not there, a sheet's tracks and a song that is in it twice included.
#[test]
fn a_playlist_written_to_a_file_is_read_as_the_same_list() {
    for seed in seeds(2) {
        let mut run = Run::new(seed.wrapping_add(2 << 32));
        for _ in 0..25 {
            run.step();
        }
        for list in run.library.playlists() {
            let songs: Vec<TrackId> = run
                .library
                .playlist_items(list.id)
                .iter()
                .map(|item| item.track_id)
                .collect();
            let file = run.env.dir.path().join("list.m3u8");
            let written = run.library.export_m3u8(list.id, &file).unwrap();
            assert_eq!(written, songs.len());
            let read = run.library.import_m3u8(&file).unwrap();
            let again: Vec<TrackId> = run
                .library
                .playlist_items(read.playlist_id)
                .iter()
                .map(|item| item.track_id)
                .collect();
            assert_eq!(again, songs, "{:?}", fs::read_to_string(&file));
            run.library.delete_playlist(read.playlist_id).unwrap();
        }
        run.same_when_opened_anew();
    }
}

// ---- what the screens ask ----------------------------------------------------------------

/// The words the names in [`random_tracks`] are made of.
const WORDS: [&str; 24] = [
    "Love",
    "love",
    "LOVER",
    "밤편지",
    "\u{1107}\u{1161}\u{11B7}",
    "가을 아침",
    "Café",
    "Cafe\u{301}",
    "ＦＵＬＬ",
    "7",
    "12\"",
    "“Quoted”",
    "AC/DC",
    "ㅋㅋㅋ",
    "it’s",
    "don't",
    "re:make",
    "日本語",
    "one-two",
    "Straße",
    "ﬁne",
    "100%",
    "a\tb",
    "x  y",
];

/// A number of tracks with names of a few words, so that they share many of them.
fn random_tracks(dice: &mut Dice, count: usize, now: i64) -> Vec<Track> {
    fn name(dice: &mut Dice, empty: usize) -> String {
        if dice.chance(empty) {
            return String::new();
        }
        let words: Vec<&str> = (0..=dice.below(3)).map(|_| dice.one(&WORDS)).collect();
        words.join(" ")
    }
    (1..=count as TrackId)
        .map(|id| {
            let credits = Credits {
                composers: (0..dice.below(3)).map(|_| name(dice, 0)).collect(),
                conductors: (0..dice.below(2)).map(|_| name(dice, 0)).collect(),
                work: name(dice, 60),
                ..Credits::default()
            };
            let artist = match dice.below(4) {
                0 => format!("{}; {}", name(dice, 0), name(dice, 0)),
                1 => format!("{} feat. {}", name(dice, 0), name(dice, 0)),
                _ => name(dice, 15),
            };
            let (album, album_artist) = (name(dice, 20), name(dice, 60));
            let path = PathBuf::from(format!("/m/{}/{id}.flac", dice.below(3)));
            let (codec, bits) = dice.one(&[("FLAC", 16), ("FLAC", 24), ("MP3", 0), ("AAC", 0)]);
            let ago = |dice: &mut Dice| now - 86_400 * dice.below(400) as i64 - 3_600;
            let played = dice.chance(60).then(|| ago(dice));
            Track {
                id,
                root_id: Some(1),
                available: dice.chance(85),
                title: name(dice, 10),
                album_key: album_key(&album, &album_artist, false, &path),
                artist,
                album_artist,
                album,
                path,
                disc_no: dice.one(&[None, Some(1), Some(2)]),
                track_no: dice.one(&[None, Some(1), Some(2), Some(3)]),
                year: dice.one(&[None, Some(1999), Some(2004), Some(2020)]),
                genre: dice
                    .one(&["", "Rock", "rock; Indie", "발라드", "Jazz/Rock"])
                    .into(),
                credits: credits.kept(),
                duration_ms: dice.one(&[0, 59_999, 60_000, 239_000, 600_000]),
                codec: codec.into(),
                container: codec.into(),
                sample_rate: dice.one(&[44_100, 96_000]),
                channels: 2,
                bit_depth: (bits > 0).then_some(bits),
                bitrate_kbps: dice.one(&[None, Some(320), Some(900)]),
                file_size: 1 + dice.below(3) as u64,
                mtime_ns: 1,
                replaygain: Default::default(),
                measured: None,
                unmeasurable: false,
                check: None,
                art_id: None,
                favorite: dice.chance(30),
                rating: dice.below(6) as u8,
                play_count: played.map_or(0, |_| 1 + dice.below(4) as u32),
                last_played_at: played,
                added_at: ago(dice),
            }
        })
        .collect()
}

/// Text as it is compared, worked out here once more: compatibility forms and letter
/// case are one, and a control character is a space.
fn plain(text: &str) -> String {
    let forms: String = text.nfkc().flat_map(char::to_lowercase).collect();
    let jamo = |c: char| match c {
        '\u{1100}'..='\u{1112}' => "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
            .chars()
            .nth(c as usize - 0x1100)
            .unwrap(),
        c if c.is_control() => ' ',
        c => c,
    };
    forms.chars().map(jamo).collect()
}

/// The name of an artist as it is told from others: [`plain`], with blanks in a row as
/// one.
fn artist_name(text: &str) -> String {
    plain(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [`plain`] as it is looked through: the quotes are not looked for.
fn looked_through(text: &str) -> String {
    plain(text).replace(['"', '“', '”'], "")
}

/// Every syllable as the consonant it begins with.
fn initials(text: &str) -> String {
    let first = |c: char| match c {
        '가'..='힣' => "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
            .chars()
            .nth((c as usize - '가' as usize) / 588)
            .unwrap(),
        c => c,
    };
    text.chars().map(first).collect()
}

/// Whether one of `texts` holds `wanted`, both as they were written.
fn holds(texts: &[&str], wanted: &str) -> bool {
    let wanted = looked_through(wanted);
    let wanted = wanted.trim();
    let only_initials = wanted.chars().all(|c| ('ㄱ'..='ㅎ').contains(&c));
    texts.iter().any(|text| {
        let text = looked_through(text);
        text.contains(wanted) || (only_initials && initials(&text).contains(wanted))
    })
}

type Condition = Box<dyn Fn(&Track) -> bool>;

/// A part of a search as it is typed, and what it asks for.
fn random_condition(dice: &mut Dice, tracks: &[Track], now: i64) -> (String, Condition) {
    let credits = |t: &Track| t.credits.as_deref().cloned().unwrap_or_default();
    let some = dice.pick(tracks).expect("tracks").clone();
    // Words that a song has, or any others; whole, a part, or their initials.
    let mut text = match dice.below(6) {
        0 => some.title,
        1 => some.artist,
        2 => some.album,
        3 => credits(&some).composers.concat(),
        _ => dice.one(&WORDS).to_string(),
    };
    text.retain(|c| !matches!(c, '"' | '“' | '”'));
    if dice.chance(40) {
        let words: Vec<&str> = text.split_whitespace().collect();
        text = dice.pick(&words).map_or(String::new(), |w| w.to_string());
    }
    if dice.chance(25) {
        text = initials(&plain(&text));
    }
    match dice.below(3) {
        0 => text = text.nfd().collect(),
        1 => text = text.to_uppercase(),
        _ => {}
    }
    if text.trim().is_empty() || text.contains(':') {
        text = "love".into();
    }
    let typed = format!("\"{text}\"");
    let colon = dice.one(&[":", "："]);
    let field = |name: &str| format!("{name}{colon}{typed}");
    let (from, to) = (dice.below(4) as u32, 3 + dice.below(3) as u32);
    match dice.below(16) {
        0 => (field("title"), Box::new(move |t| holds(&[&t.title], &text))),
        1 => (
            field("아티스트"),
            Box::new(move |t| holds(&[&t.artist, &t.album_artist], &text)),
        ),
        2 => (field("Album"), Box::new(move |t| holds(&[&t.album], &text))),
        3 => (
            field("composer"),
            Box::new(move |t| {
                let names = credits(t).composers;
                holds(&names.iter().map(String::as_str).collect::<Vec<_>>(), &text)
            }),
        ),
        4 => (
            field("지휘자"),
            Box::new(move |t| {
                let names = credits(t).conductors;
                holds(&names.iter().map(String::as_str).collect::<Vec<_>>(), &text)
            }),
        ),
        5 => (
            field("work"),
            Box::new(move |t| holds(&[&credits(t).work], &text)),
        ),
        6 => {
            let genre = dice.one(&["rock", "발라드", "ㅂㄹㄷ", "INDIE", "pop"]);
            (
                format!("genre:{genre}"),
                Box::new(move |t| holds(&[&t.genre], genre)),
            )
        }
        7 => (
            format!("year:{}-{}", 1999 + from, 2000 + 5 * to),
            Box::new(move |t| {
                t.year
                    .is_some_and(|y| (1999 + from as i32..=2000 + 5 * to as i32).contains(&y))
            }),
        ),
        8 => (
            format!("plays:>={from}"),
            Box::new(move |t| t.play_count >= from),
        ),
        9 => (
            format!("rating:{from}..{to}"),
            Box::new(move |t| (from..=to).contains(&u32::from(t.rating))),
        ),
        10 => {
            let wanted = dice.chance(50);
            (
                format!("fav:{}", if wanted { "yes" } else { "no" }),
                Box::new(move |t| t.favorite == wanted),
            )
        }
        11 => {
            let days = 1 + dice.below(300) as i64;
            (
                format!("added:{days}d"),
                Box::new(move |t| t.added_at >= now - days * 86_400),
            )
        }
        12 => {
            let days = 1 + dice.below(300) as i64;
            (
                format!("played:>{days}일"),
                Box::new(move |t| t.last_played_at.is_some_and(|at| at < now - days * 86_400)),
            )
        }
        13 => (
            format!("length:<={to}분"),
            Box::new(move |t| t.duration_ms > 0 && t.duration_ms / 60_000 <= u64::from(to)),
        ),
        14 => {
            let format = dice.one(&["lossless", "mp3", "aac"]);
            (
                format!("format:{format}"),
                Box::new(move |t| match format {
                    "lossless" => t.codec == "FLAC",
                    codec => t.codec.eq_ignore_ascii_case(codec),
                }),
            )
        }
        _ => (
            typed,
            Box::new(move |t| {
                let credits = credits(t);
                let mut texts = vec![&*t.title, &*t.artist, &*t.album, &*t.album_artist];
                texts.extend(credits.composers.iter().map(String::as_str));
                holds(&texts, &text)
            }),
        ),
    }
}

/// A search gives the songs that each of its parts holds for, whether the list is
/// searched whole or asked song by song, and a smart playlist that is read into its
/// conditions and written down again gives the same songs.
#[test]
fn a_search_gives_the_songs_each_of_its_parts_holds_for() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    for seed in seeds(40) {
        let mut dice = Dice::new(seed + (3 << 32));
        let snapshot = {
            let count = 1 + dice.below(60);
            LibrarySnapshot::from_tracks(random_tracks(&mut dice, count, now))
        };
        let tracks: Vec<Track> = snapshot.tracks.iter().map(|t| (**t).clone()).collect();
        for _ in 0..60 {
            let parts: Vec<(String, Condition)> = (0..=dice.below(3))
                .map(|_| random_condition(&mut dice, &tracks, now))
                .collect();
            let typed: Vec<&str> = parts.iter().map(|(typed, _)| typed.as_str()).collect();
            let query = typed.join(dice.one(&[" ", "  ", "\u{3000}"]));
            let naive: Vec<u32> = (0..tracks.len() as u32)
                .filter(|&i| parts.iter().all(|(_, holds)| holds(&tracks[i as usize])))
                .collect();
            assert_eq!(snapshot.search(&query), naive, "seed {seed}: {query}");
            let prepared = LibrarySnapshot::prepare_query(&query);
            let one_by_one: Vec<u32> = (0..tracks.len() as u32)
                .filter(|&i| snapshot.matches(i, &prepared))
                .collect();
            assert_eq!(one_by_one, naive, "seed {seed}, song by song: {query}");
            let written = Rules::of(&query).query();
            assert_eq!(
                snapshot.search(&written),
                naive,
                "seed {seed}: {query} written again as {written}"
            );
            assert_eq!(Rules::of(&written).query(), written, "seed {seed}: {query}");
            // (An order and a number of songs stand anywhere among the parts.)
            let column = dice.one(&["title", "-year", "plays", "-added", "rating", "길이"]);
            let (order, most) = (format!("sort:{column}"), 1 + dice.below(8));
            let query = match dice.chance(50) {
                true => format!("{order} {query} limit:{most}"),
                false => format!("limit:{most} {query} {order}"),
            };
            let first = snapshot.search(&query);
            assert_eq!(first.len(), naive.len().min(most), "seed {seed}: {query}");
            assert!(
                first.iter().all(|i| naive.contains(i)),
                "seed {seed}: {query}"
            );
            let written = Rules::of(&query).query();
            assert_eq!(snapshot.search(&written), first, "seed {seed}: {written}");
        }
    }
}

/// What a list is sorted by, worked out from the song itself. `None`: not known, which
/// comes last either way.
fn sorted_by(track: &Track, key: SortKey) -> Option<Vec<i64>> {
    let number = |n: i64| Some(vec![n]);
    match key {
        SortKey::Duration => (track.duration_ms > 0).then(|| vec![track.duration_ms as i64]),
        SortKey::TrackNo => track
            .track_no
            .map(|n| vec![i64::from(track.disc_no.unwrap_or(1)), i64::from(n)]),
        SortKey::Year => track.year.map(|y| vec![i64::from(y)]),
        SortKey::DateAdded => number(track.added_at),
        SortKey::PlayCount => number(i64::from(track.play_count)),
        SortKey::LastPlayed => number(track.last_played_at.unwrap_or(i64::MIN)),
        SortKey::Rating => number(i64::from(track.rating)),
        _ => None,
    }
}

/// Sorting a list only moves its songs: each is there once, songs that are alike in the
/// column stay as they were to each other, what is not known comes last either way, and
/// the order is the same whatever the list was in before. `sort:` and `limit:` in a
/// search give the first songs of that very order.
#[test]
fn a_sorted_list_has_each_song_once_and_in_its_order() {
    const KEYS: [(SortKey, &str); 11] = [
        (SortKey::Title, "title"),
        (SortKey::Artist, "artist"),
        (SortKey::Album, "album"),
        (SortKey::Duration, "length"),
        (SortKey::TrackNo, ""),
        (SortKey::Year, "year"),
        (SortKey::DateAdded, "added"),
        (SortKey::PlayCount, "plays"),
        (SortKey::LastPlayed, "played"),
        (SortKey::Rating, "rating"),
        (SortKey::Format, "format"),
    ];
    for seed in seeds(40) {
        let mut dice = Dice::new(seed + (4 << 32));
        let count = 1 + dice.below(60);
        let snapshot = LibrarySnapshot::from_tracks(random_tracks(&mut dice, count, 1_800_000_000));
        let track = |i: u32| &*snapshot.tracks[i as usize];
        let mut mixed: Vec<u32> = (0..count as u32).collect();
        for at in (1..count).rev() {
            mixed.swap(at, dice.below(at + 1));
        }
        for (key, name) in KEYS {
            for ascending in [true, false] {
                let what = format!("seed {seed}: {key:?}, ascending {ascending}");
                let mut list = mixed.clone();
                snapshot.sort(&mut list, key, ascending);
                let place = |of: &[u32], i: u32| of.iter().position(|&x| x == i).unwrap();
                let each: BTreeSet<u32> = list.iter().copied().collect();
                assert_eq!((list.len(), each.len()), (count, count), "{what}");
                let text = |i: u32| match key {
                    SortKey::Title => Some(&track(i).title),
                    SortKey::Artist => Some(&track(i).artist),
                    SortKey::Album => Some(&track(i).album),
                    _ => None,
                };
                for pair in list.windows(2) {
                    let (a, b) = (pair[0], pair[1]);
                    let kept = place(&mixed, a) < place(&mixed, b);
                    if let (Some(one), Some(other)) = (text(a), text(b)) {
                        assert!(!one.is_empty() || other.is_empty(), "{what}: empty first");
                        assert!(kept || plain(one) != plain(other), "{what}: {one} {other}");
                    } else if key != SortKey::Format {
                        let (one, other) = (sorted_by(track(a), key), sorted_by(track(b), key));
                        assert!(one.is_some() || other.is_none(), "{what}: unknown first");
                        assert!(kept || one != other, "{what}: {one:?}");
                        if let (Some(one), Some(other)) = (one, other) {
                            let right = if ascending {
                                one <= other
                            } else {
                                one >= other
                            };
                            assert!(right, "{what}: {one:?} before {other:?}");
                        }
                    }
                }
                let mut again = list.clone();
                snapshot.sort(&mut again, key, ascending);
                assert_eq!(again, list, "{what}: sorted twice");
                // One way and the other are each other's mirror but for what is alike.
                let mut shown: Vec<u32> = (0..count as u32).collect();
                snapshot.sort(&mut shown, key, ascending);
                let most = 1 + dice.below(count);
                if !name.is_empty() {
                    let newest_first = matches!(
                        key,
                        SortKey::DateAdded
                            | SortKey::PlayCount
                            | SortKey::LastPlayed
                            | SortKey::Rating
                    );
                    let turned = if ascending == newest_first { "-" } else { "" };
                    let query = format!("sort:{turned}{name} limit:{most}");
                    assert_eq!(snapshot.search(&query), shown[..most], "{what}: {query}");
                }
            }
        }
    }
}

/// Every song is on one album, and on the page of each artist it is filed under; the
/// numbers shown are those of the songs, and each way to a page leads to it.
#[test]
fn albums_and_artists_hold_every_song_where_it_belongs() {
    for seed in seeds(40) {
        let mut dice = Dice::new(seed + (5 << 32));
        let count = 1 + dice.below(60);
        let snapshot = LibrarySnapshot::from_tracks(random_tracks(&mut dice, count, 1_800_000_000));
        let mut on_albums: Vec<u32> = Vec::new();
        for (at, album) in snapshot.albums().iter().enumerate() {
            let what = format!("seed {seed}, {album:?}");
            assert_eq!(snapshot.album_index(album.key), Some(at as u32), "{what}");
            let mut length = 0;
            for &i in &album.tracks {
                let track = &snapshot.tracks[i as usize];
                assert_eq!(plain(&track.album), plain(&album.title), "{what}");
                assert_eq!(
                    snapshot.shown_album_key(track.album_key),
                    album.key,
                    "{what}"
                );
                length += track.duration_ms;
            }
            assert_eq!(album.duration_ms, length, "{what}");
            on_albums.extend(&album.tracks);
        }
        on_albums.sort_unstable();
        assert_eq!(
            on_albums,
            (0..count as u32).collect::<Vec<_>>(),
            "seed {seed}"
        );

        // By artist: the names a song is filed under, told apart here.
        let mut filed: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for (i, track) in snapshot.tracks.iter().enumerate() {
            let names: Vec<&str> = if track.album_artist.is_empty() {
                let before_guests = track.artist.split(" feat. ").next().unwrap_or("");
                before_guests.split(';').collect()
            } else {
                vec![&track.album_artist]
            };
            for name in names {
                filed.entry(artist_name(name)).or_default().insert(i as u32);
            }
        }
        let mut shown: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for artist in snapshot.artists() {
            let songs = snapshot.artist_tracks(artist);
            assert_eq!(songs.len(), artist.track_count, "seed {seed}, {artist:?}");
            let found = snapshot.artist_named(&artist.name).expect("the artist");
            assert_eq!(found, artist, "seed {seed}");
            let name = artist_name(&artist.name);
            let known = shown.insert(name, songs.into_iter().collect());
            assert!(known.is_none(), "seed {seed}: {} twice", artist.name);
        }
        assert_eq!(shown, filed, "seed {seed}");
    }
}

/// The statistics of a year count the plays of that year and no others, wherever the
/// clocks stand and when they are moved, and their numbers are those one gets by
/// counting.
#[test]
fn statistics_count_each_play_once_in_its_year() {
    for seed in seeds(40) {
        let mut dice = Dice::new(seed + (6 << 32));
        // The clocks of a place: so far from UTC, and an hour more for a part of the
        // year, in the north or in the south.
        let winter = (dice.below(105) as i32 - 48) * 900;
        let (moved, south) = (dice.chance(60), dice.chance(50));
        let offset_at = |at: i64| {
            let day = at.rem_euclid(31_556_952) / 86_400;
            let summer = (85..300).contains(&day) != south;
            winter + if moved && summer { 3_600 } else { 0 }
        };
        let year_at = |at: i64| stats::year_of(at, offset_at(at));
        let count = 1 + dice.below(40);
        let snapshot = LibrarySnapshot::from_tracks(random_tracks(&mut dice, count, 1_800_000_000));
        let (first, last) = (2019, 2027);
        let begins = |year: i32| stats::year_span_by(year, offset_at).0;
        let mut plays: Vec<(TrackId, i64, Option<u64>)> = Vec::new();
        for year in first..=last {
            let (from, until) = stats::year_span_by(year, offset_at);
            assert_eq!(until, begins(year + 1), "seed {seed}: no gap after {year}");
            assert!(
                (365..=366).contains(&((until - from) / 86_400)),
                "seed {seed}"
            );
            // At midnight, the second before, and at any time.
            for at in [from, from - 1, from + dice.below(31_000_000) as i64] {
                // (Also of a song that is not in the library any more.)
                let song = 1 + dice.below(count + 2) as TrackId;
                let heard = dice.chance(70).then(|| dice.below(200_000) as u64);
                plays.push((song, at, heard));
            }
            assert_eq!(year_at(from), year, "seed {seed}");
            assert_eq!(year_at(from - 1), year - 1, "seed {seed}");
        }
        let mut counted = 0;
        for year in first - 1..=last {
            let (from, until) = stats::year_span_by(year, offset_at);
            let its: Vec<_> = plays
                .iter()
                .copied()
                .filter(|(_, at, _)| (from..until).contains(at))
                .collect();
            assert!(
                its.iter().all(|(_, at, _)| year_at(*at) == year),
                "seed {seed}"
            );
            counted += its.len();
            let shown = stats::listening(&snapshot, &its);
            let known: Vec<(&Track, Option<u64>)> = its
                .iter()
                .filter_map(|(id, _, heard)| Some((&**snapshot.get(*id)?, *heard)))
                .collect();
            assert_eq!(shown.plays, known.len(), "seed {seed}");
            let heard: u64 = known
                .iter()
                .map(|(t, ms)| ms.unwrap_or(t.duration_ms))
                .sum();
            assert_eq!(shown.listened_ms, heard, "seed {seed}");
            let mut songs: BTreeMap<TrackId, usize> = BTreeMap::new();
            let mut genres: BTreeMap<String, usize> = BTreeMap::new();
            let mut artists: BTreeMap<String, usize> = BTreeMap::new();
            let mut albums: BTreeMap<u64, usize> = BTreeMap::new();
            for (track, _) in &known {
                *songs.entry(track.id).or_default() += 1;
                *albums
                    .entry(snapshot.shown_album_key(track.album_key))
                    .or_default() += 1;
                let its: BTreeSet<String> = track
                    .genre
                    .split([';', '/'])
                    .map(|g| plain(g.trim()))
                    .collect();
                for genre in its.into_iter().filter(|g| !g.is_empty()) {
                    *genres.entry(genre).or_default() += 1;
                }
                let i = snapshot.index_of(track.id).unwrap();
                for artist in snapshot.artists() {
                    if !artist.name.is_empty() && snapshot.artist_tracks(artist).contains(&i) {
                        *artists.entry(artist_name(&artist.name)).or_default() += 1;
                    }
                }
            }
            assert_eq!(shown.songs, songs.len(), "seed {seed}");
            fn top<K>(counts: &BTreeMap<K, usize>) -> Vec<usize> {
                let mut numbers: Vec<usize> = counts.values().copied().collect();
                numbers.sort_unstable_by(|a, b| b.cmp(a));
                numbers.truncate(stats::TOP);
                numbers
            }
            let numbers: Vec<usize> = shown.top_songs.iter().map(|(_, n)| *n).collect();
            assert_eq!(numbers, top(&songs), "seed {seed}");
            assert!(shown.top_songs.iter().all(|(id, n)| songs[id] == *n));
            let numbers: Vec<usize> = shown.top_albums.iter().map(|(_, _, _, n)| *n).collect();
            assert_eq!(numbers, top(&albums), "seed {seed}");
            assert!(
                shown
                    .top_albums
                    .iter()
                    .all(|(key, _, _, n)| albums[key] == *n)
            );
            for (list, counts) in [(&shown.top_genres, &genres), (&shown.top_artists, &artists)] {
                let numbers: Vec<usize> = list.iter().map(|(_, n)| *n).collect();
                assert_eq!(numbers, top(counts), "seed {seed}");
                for (name, n) in list {
                    assert_eq!(counts.get(&plain(name)), Some(n), "seed {seed}: {name}");
                }
            }
        }
        assert_eq!(
            counted,
            plays.len(),
            "seed {seed}: each play is of one year"
        );
    }
}

/// What the radio picks can be played, is not what it was told to leave out and is no
/// song twice; it picks as many as are asked for while there are any. And the groups of
/// copies hold a song once at most, with every other song of its name.
#[test]
fn radio_and_copies_name_songs_that_are_there_and_none_twice() {
    for seed in seeds(40) {
        let mut dice = Dice::new(seed + (7 << 32));
        let count = 2 + dice.below(60);
        let now = 1_800_000_000;
        let snapshot = LibrarySnapshot::from_tracks(random_tracks(&mut dice, count, now));
        let tracks = &snapshot.tracks;
        for _ in 0..10 {
            let after = &tracks[dice.below(count)];
            let left_out: HashSet<TrackId> = (0..dice.below(count))
                .map(|_| 1 + dice.below(count) as TrackId)
                .collect();
            let wanted = dice.below(12);
            let picked = radio::picks(tracks, after, &left_out, wanted, now, dice.next());
            let can_be: HashSet<TrackId> = tracks
                .iter()
                .filter(|t| t.available && t.id != after.id && !left_out.contains(&t.id))
                .map(|t| t.id)
                .collect();
            let each: HashSet<TrackId> = picked.iter().copied().collect();
            assert_eq!(each.len(), picked.len(), "seed {seed}: a song twice");
            assert!(each.is_subset(&can_be), "seed {seed}: {picked:?}");
            assert_eq!(picked.len(), wanted.min(can_be.len()), "seed {seed}");
        }

        let groups = duplicates::groups(tracks, |id| dice_print(seed, id));
        let mut grouped = HashSet::new();
        for group in &groups {
            assert!(group.songs.len() > 1, "seed {seed}");
            let firsts = group.songs.iter().filter(|(_, kin)| *kin == Kinship::First);
            assert_eq!(firsts.count(), 1, "seed {seed}");
            assert_eq!(group.songs[0].1, Kinship::First, "seed {seed}");
            for (song, _) in &group.songs {
                assert!(song.available && grouped.insert(song.id), "seed {seed}");
            }
        }
        let name = |t: &Track| (plain(t.artist.trim()), plain(t.title.trim()));
        for one in tracks.iter().filter(|t| t.available) {
            let (artist, title) = name(one);
            let alike: BTreeSet<TrackId> = tracks
                .iter()
                .filter(|t| t.available && name(t) == name(one))
                .map(|t| t.id)
                .collect();
            if artist.is_empty() || title.is_empty() || alike.len() < 2 {
                assert!(!grouped.contains(&one.id), "seed {seed}: {}", one.title);
                continue;
            }
            let group = groups
                .iter()
                .find(|group| group.songs.iter().any(|(song, _)| song.id == one.id))
                .unwrap_or_else(|| panic!("seed {seed}: {} is in no group", one.title));
            let its: BTreeSet<TrackId> = group.songs.iter().map(|(song, _)| song.id).collect();
            assert_eq!(its, alike, "seed {seed}");
        }
    }
}

/// The print of a song's sound, where one is known: some songs share one.
fn dice_print(seed: u64, id: TrackId) -> Option<[u8; 16]> {
    let mut dice = Dice::new(seed.wrapping_mul(1_000).wrapping_add(id as u64));
    dice.chance(60).then(|| [dice.below(3) as u8; 16])
}

// ---- two at once -------------------------------------------------------------------------

/// What a listener does while the folders are scanned, and what of it is to be found
/// afterwards.
#[derive(Default)]
struct Listener {
    hearts: HashMap<TrackId, bool>,
    stars: HashMap<TrackId, u8>,
    plays: Vec<(TrackId, i64)>,
    log: Vec<String>,
}

impl Listener {
    /// Edits the library for as long as `scans` says, with songs that may go or be
    /// taken into others at any moment: such a one is not there, and that is all.
    fn edit(&mut self, library: &Library, dice: &mut Dice, clock: &mut i64, scans: &AtomicBool) {
        let mut left = 12;
        while left > 0 || scans.load(Ordering::Relaxed) {
            left -= i32::from(left > 0);
            let mut tracks = library.snapshot().tracks.clone();
            tracks.retain(|t| t.title != "Anchor");
            tracks.sort_by_key(|t| t.id);
            let Some(song) = dice.pick(&tracks).cloned() else {
                continue;
            };
            let id = song.id;
            let what = match dice.below(12) {
                0 | 1 => {
                    let on = dice.chance(70);
                    library.set_favorite(&[id], on).unwrap();
                    // (Unless it went in this very moment.)
                    if library.track(id).is_some() {
                        // (It is the last word on the songs that were taken into it, too.)
                        self.hearts
                            .retain(|other, _| library.merged_into(*other) != Some(id));
                        self.hearts.insert(id, on);
                    }
                    format!("favourite {on}")
                }
                2 => {
                    let stars = 1 + dice.below(5) as u8;
                    library.set_rating(&[id], stars).unwrap();
                    if library.track(id).is_some() {
                        self.stars.insert(id, stars);
                    }
                    format!("{stars} stars")
                }
                3 | 4 => {
                    *clock += 1;
                    let counted = library.try_record_play(id, *clock);
                    if counted.is_ok() {
                        self.plays.push((id, *clock));
                    }
                    format!("play at {clock}: {counted:?}")
                }
                5 => format!("playlist {:?}", library.create_playlist_with("Mix", &[id])),
                6..=8 => {
                    let change = random_change(dice);
                    let corrected = library.correct(&[id], &change).unwrap();
                    if dice.chance(40) {
                        library.restore_corrections(&corrected).unwrap();
                    }
                    format!("correct {change:?}")
                }
                9 | 10 => {
                    let other = dice.pick(&tracks).expect("a song").id;
                    let folded = library.fold_copy(id, other);
                    if let Ok(folded) = &folded {
                        let undone = library.unlink(folded);
                        format!("fold into {other} and back: {undone:?}")
                    } else {
                        format!("fold into {other}: not done")
                    }
                }
                _ => {
                    let gone = library.missing_tracks();
                    match dice.pick(&gone) {
                        Some(gone) => {
                            let linked = library.link_missing(gone.id, id).map(|_| ());
                            format!("link {} to it: {linked:?}", gone.id)
                        }
                        None => "nothing is missing".into(),
                    }
                }
            };
            self.log.push(format!("{id}: {what}"));
            std::thread::sleep(Duration::from_micros(dice.below(1_500) as u64));
        }
    }

    /// Whether the library has what was given last to each song, or to the one it was
    /// taken into.
    fn finds_it_all(&self, library: &Library) {
        let now = |id: TrackId| {
            let into = library.track(id).or_else(|| {
                let into = library.merged_into(id)?;
                library.track(into)
            })?;
            Some((into.id != id, into))
        };
        for (id, heart) in &self.hearts {
            if let Some((merged, song)) = now(*id) {
                assert!(
                    song.favorite || !heart,
                    "a heart is lost: {id} {}",
                    brief(&song)
                );
                assert!(!song.favorite || *heart || merged || self.took(library, *id));
            } else {
                assert!(!heart, "a song with a heart is gone: {id}");
            }
        }
        for (id, stars) in &self.stars {
            let Some((merged, song)) = now(*id) else {
                panic!("a song with stars is gone: {id}");
            };
            assert!(
                song.rating == *stars || (merged && song.rating > 0),
                "{stars} stars are lost: {id} {}",
                brief(&song)
            );
        }
        let history = library.plays_since(0);
        for (id, at) in &self.plays {
            if let Some((_, song)) = now(*id) {
                let there = history
                    .iter()
                    .any(|play| (play.0, play.1) == (song.id, *at));
                assert!(there, "a play is lost: {id} at {at} {}", brief(&song));
            }
        }
        for song in &library.snapshot().tracks {
            let plays = history.iter().filter(|play| play.0 == song.id).count();
            assert_eq!(song.play_count as usize, plays, "{}", brief(song));
        }
    }

    /// Whether another song was taken into this one (and brought its marks).
    fn took(&self, library: &Library, id: TrackId) -> bool {
        (1..2_000).any(|other| library.merged_into(other) == Some(id))
    }
}

/// The listener goes on editing while files change and folders are scanned: in the end
/// the library is what its files say, what its database holds, and has all that was
/// given to its songs, whichever of the two came first each time.
#[test]
fn edits_during_scans_are_neither_lost_nor_half_done() {
    for seed in seeds(3) {
        let mut run = Run::new(seed + (8 << 32));
        run.sheets = false;
        let mut listener = Listener::default();
        for _ in 0..4 {
            let scans = AtomicBool::new(true);
            let library = Arc::clone(&run.library);
            let (mut dice, mut clock) = (Dice::new(run.dice.next()), run.clock);
            std::thread::scope(|scope| {
                let edits = scope.spawn(|| {
                    listener.edit(&library, &mut dice, &mut clock, &scans);
                });
                for _ in 0..5 {
                    for _ in 0..1 + run.dice.below(3) {
                        run.change_files();
                    }
                    run.library.rescan();
                    if run.dice.chance(60) {
                        wait_scan(&run.library);
                    }
                }
                wait_scan(&run.library);
                scans.store(false, Ordering::Relaxed);
                edits.join().expect("the listener's thread");
            });
            run.clock = clock;
            run.log.append(&mut listener.log);
            wait_scan(&run.library);
            run.same_when_opened_anew();
            rescan(&run.library);
            run.same_when_opened_anew();
            listener.finds_it_all(&run.library);
        }
        run.library.shutdown();
    }
}
