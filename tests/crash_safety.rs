//! The app's process is killed at any moment (a crash, a power key held down, a phone
//! that takes the memory back): what was done before is there at the next start, what
//! was being done was done whole or not at all, and nothing half written is taken for
//! something good.
//!
//! The work is done by a process of its own: this test program started again with
//! [`FOLDER`] set. It tells each thing it is about to do and that it has done it; the
//! test kills it in the middle and looks at what is there against a plain model.
//!
//! Every run is made from its seed, but where the kill lands is up to the clock. A
//! longer search: `ONEUM_MODEL_SEEDS=100`.
#[path = "library_support.rs"]
mod support;

use oneum::app::settings::{Settings, SmartPlaylist};
use oneum::library::correct::{Change, FieldChange};
use oneum::library::{Library, LibraryError};
use oneum::model::TrackId;
use oneum::storage::settings::{load_json, save_json_atomic};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use support::{TIMEOUT, write_wav_of};

/// The folder the worker process works in; without it the worker test does nothing.
const FOLDER: &str = "ONEUM_CRASH_FOLDER";

fn seeds(usual: u64) -> std::ops::RangeInclusive<u64> {
    let of = |name: &str| std::env::var(name).ok().and_then(|n| n.parse().ok());
    let first: u64 = of("ONEUM_MODEL_FIRST").unwrap_or(1);
    first..=of("ONEUM_MODEL_SEEDS").unwrap_or(usual)
}

struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Dice {
        Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, end: usize) -> usize {
        ((self.next() >> 16) % end.max(1) as u64) as usize
    }
    /// A few of `from`, in any order, one of them more than once now and then.
    fn some(&mut self, from: &[String], most: usize) -> Vec<String> {
        if from.is_empty() {
            return Vec::new();
        }
        (0..1 + self.below(most))
            .map(|_| from[self.below(from.len())].clone())
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Song {
    rating: u8,
    favorite: bool,
    plays: Vec<(i64, Option<u64>)>,
    /// The title it was corrected to.
    title: Option<String>,
    resume: Option<u64>,
}

/// What the listener has: the songs by their names (`n` is the folder `n` of the music
/// folder), and all that hangs on them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Have {
    songs: BTreeMap<String, Song>,
    /// Taken out of the library, the files left in their place.
    removed: BTreeSet<String>,
    lists: Vec<(String, Vec<String>)>,
    queue: Vec<String>,
    session: Option<String>,
    settings: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Deed {
    NewFile(String),
    Rate(Vec<String>, u8),
    Favorite(Vec<String>, bool),
    Play(String, i64),
    Listened(String, u64),
    Resume(String, Option<u64>),
    Correct(Vec<String>, Option<String>),
    NewList(String, Vec<String>),
    RenameList(usize, String),
    DeleteList(usize),
    AddTo(usize, Vec<String>),
    Replace(usize, Vec<String>),
    TakeFrom(usize, Vec<usize>),
    Move(usize, Vec<usize>, usize),
    Session(Option<Vec<String>>, String),
    Remove(Vec<String>),
    RestoreRemoved,
    Settings(usize),
    /// Written beside the library, where nothing of the model changes.
    Export,
    ExportList(usize),
    /// A copy of the database, at this time.
    BackUp(i64),
    Rescan,
}

impl Have {
    fn after(&self, deed: &Deed) -> Have {
        let mut have = self.clone();
        match deed.clone() {
            Deed::NewFile(name) => {
                have.songs.entry(name).or_default();
            }
            Deed::Rate(names, rating) => {
                for name in names {
                    have.songs.get_mut(&name).unwrap().rating = rating;
                }
            }
            Deed::Favorite(names, favorite) => {
                for name in names {
                    have.songs.get_mut(&name).unwrap().favorite = favorite;
                }
            }
            Deed::Play(name, at) => have.songs.get_mut(&name).unwrap().plays.push((at, None)),
            Deed::Listened(name, ms) => {
                have.songs
                    .get_mut(&name)
                    .unwrap()
                    .plays
                    .last_mut()
                    .unwrap()
                    .1 = Some(ms);
            }
            Deed::Resume(name, at) => have.songs.get_mut(&name).unwrap().resume = at,
            Deed::Correct(names, title) => {
                for name in names {
                    have.songs.get_mut(&name).unwrap().title = title.clone();
                }
            }
            Deed::NewList(name, songs) => have.lists.push((name, songs)),
            Deed::RenameList(at, name) => have.lists[at].0 = name,
            Deed::DeleteList(at) => {
                have.lists.remove(at);
            }
            Deed::AddTo(at, songs) => have.lists[at].1.extend(songs),
            Deed::Replace(at, songs) => have.lists[at].1 = songs,
            Deed::TakeFrom(at, places) => {
                let mut place = 0;
                have.lists[at].1.retain(|_| {
                    place += 1;
                    !places.contains(&(place - 1))
                });
            }
            Deed::Move(at, places, to) => {
                let list = &mut have.lists[at].1;
                let (mut moved, mut rest) = (Vec::new(), Vec::new());
                for (place, song) in list.drain(..).enumerate() {
                    let part = if places.contains(&place) {
                        &mut moved
                    } else {
                        &mut rest
                    };
                    part.push(song);
                }
                let to = to.min(rest.len());
                rest.splice(to..to, moved);
                *list = rest;
            }
            Deed::Session(queue, value) => {
                if let Some(queue) = queue {
                    have.queue = queue;
                }
                have.session = Some(value);
            }
            Deed::Remove(names) => {
                for name in names {
                    have.songs.remove(&name);
                    have.queue.retain(|song| *song != name);
                    for (_, list) in &mut have.lists {
                        list.retain(|song| *song != name);
                    }
                    have.removed.insert(name);
                }
            }
            Deed::RestoreRemoved => {
                for name in std::mem::take(&mut have.removed) {
                    have.songs.insert(name, Song::default());
                }
            }
            Deed::Settings(n) => have.settings = n,
            Deed::Export | Deed::ExportList(_) | Deed::BackUp(_) | Deed::Rescan => {}
        }
        have
    }
}

/// The settings numbered `n`: more in them the higher the number's last digits, so that
/// one version is longer or shorter than the one before.
fn settings_of(n: usize) -> Settings {
    if n == 0 {
        return Settings::default();
    }
    Settings {
        crossfade_secs: (n % 12) as u8,
        smart_playlists: (0..1 + n % 90)
            .map(|at| SmartPlaylist {
                name: format!("search {at} of {n}"),
                query: "genre:jazz ".repeat(at % 9 + 1).trim().to_string(),
            })
            .collect(),
        ..Settings::default()
    }
}

struct Place(PathBuf);

impl Place {
    fn music(&self) -> PathBuf {
        self.0.join("music")
    }
    fn open(&self) -> (Arc<Library>, oneum::library::OpenReport) {
        Library::open(oneum::library::LibraryPaths {
            data_dir: self.0.join("data"),
            cache_dir: self.0.join("cache"),
        })
        .expect("the library opens")
    }
    fn settings(&self) -> PathBuf {
        self.0.join("data/settings.json")
    }
    fn exported(&self) -> PathBuf {
        self.0.join("out/library.json")
    }
    fn exported_list(&self) -> PathBuf {
        self.0.join("out/list.m3u8")
    }

    /// A song of its own sound and length, in a folder of its own with a cover of its
    /// own colour. It is there whole or not at all.
    fn new_file(&self, name: &str) {
        if self.music().join(name).exists() {
            return;
        }
        let made = self.0.join("made").join(name);
        let n: u32 = name.parse().unwrap();
        write_wav_of(
            &made.join("song.wav"),
            300 + 10 * n,
            20 + n,
            &[("INAM", &format!("Song {name}")), ("IART", "Artist")],
        );
        image::RgbImage::from_pixel(600, 600, image::Rgb(colour(name)))
            .save(made.join("cover.png"))
            .unwrap();
        std::fs::rename(made, self.music().join(name)).unwrap();
    }
}

fn colour(name: &str) -> [u8; 3] {
    let n: u32 = name.parse().unwrap();
    [
        (n * 37 % 256) as u8,
        (n * 91 % 256) as u8,
        (n * 53 % 256) as u8,
    ]
}

fn name_of(path: &Path) -> String {
    let folder = path.parent().unwrap().file_name().unwrap();
    folder.to_str().unwrap().to_string()
}

fn ids(library: &Library) -> HashMap<String, TrackId> {
    let snapshot = library.snapshot();
    let tracks = snapshot.tracks.iter();
    tracks.map(|t| (name_of(&t.path), t.id)).collect()
}

/// What is in the library and in the settings, in the words of the model.
fn found(place: &Place, library: &Library, removed: &BTreeSet<String>) -> Have {
    let names: HashMap<TrackId, String> = ids(library)
        .into_iter()
        .map(|(name, id)| (id, name))
        .collect();
    let mut have = Have {
        removed: removed.clone(),
        session: library.kv_read("session").unwrap(),
        ..Have::default()
    };
    // (Their names are not to be had, only how many there are.)
    if library.removed_count() != removed.len() {
        have.removed = (0..library.removed_count())
            .map(|n| format!("removed song {n}"))
            .collect();
    }
    for (id, name) in &names {
        let track = library.track(*id).unwrap();
        assert!(track.available, "{name} is there");
        let own = format!("Song {name}");
        have.songs.insert(
            name.clone(),
            Song {
                rating: track.rating,
                favorite: track.favorite,
                plays: Vec::new(),
                title: (track.title != own).then(|| track.title.clone()),
                resume: library.resume_point(*id),
            },
        );
    }
    for (id, at, listened) in library.plays_since(i64::MIN) {
        let song = have.songs.get_mut(&names[&id]).unwrap();
        song.plays.push((at, listened));
    }
    for (id, name) in &names {
        let (track, song) = (library.track(*id).unwrap(), &have.songs[name]);
        assert_eq!(
            track.play_count as usize,
            song.plays.len(),
            "plays of {name}"
        );
        assert_eq!(track.last_played_at, song.plays.last().map(|play| play.0));
    }
    for list in library.playlists() {
        let items = library.playlist_items(list.id);
        assert_eq!(items.len(), list.item_count);
        let songs = items.iter().map(|item| names[&item.track_id].clone());
        have.lists.push((list.name, songs.collect()));
    }
    // (Lists are shown by their names; the model has them in the order they were made.)
    have.lists.sort();
    let queue = library.read_queue().unwrap();
    have.queue = queue.iter().map(|(_, id)| names[id].clone()).collect();
    let settings: Settings = load_json(&place.settings());
    let first = settings.smart_playlists.first();
    have.settings = first.map_or(0, |search| {
        let number = search.name.rsplit(' ').next().unwrap();
        number.parse().unwrap()
    });
    assert!(
        settings == settings_of(have.settings),
        "the settings are whole"
    );
    have
}

fn sorted(have: &Have) -> Have {
    let mut have = have.clone();
    have.lists.sort();
    have
}

/// What `there` has another than `have`.
fn difference(there: &Have, have: &Have) -> String {
    let members = |have: &Have| -> BTreeMap<String, serde_json::Value> {
        let serde_json::Value::Object(mut all) = serde_json::to_value(have).unwrap() else {
            unreachable!("a structure");
        };
        let songs = all["songs"].take();
        let songs = songs.as_object().unwrap().clone().into_iter();
        songs
            .map(|(name, song)| (format!("song {name}"), song))
            .chain(all)
            .collect()
    };
    let (there, have) = (members(there), members(have));
    let names: BTreeSet<&String> = there.keys().chain(have.keys()).collect();
    names
        .into_iter()
        .filter(|name| there.get(*name) != have.get(*name))
        .map(|name| format!("\n{name}: {:?}, not {:?}", there.get(name), have.get(name)))
        .collect()
}

/// The next thing to do, one that can be done with what there is.
fn next_deed(dice: &mut Dice, have: &Have, files: usize, last_play: Option<&String>) -> Deed {
    let songs: Vec<String> = have.songs.keys().cloned().collect();
    let song = |dice: &mut Dice| songs[dice.below(songs.len())].clone();
    let list = dice.below(have.lists.len());
    let places = |dice: &mut Dice| -> Vec<usize> {
        let all = have.lists[list].1.len();
        (0..all).filter(|_| dice.below(3) == 0).collect()
    };
    let number = dice.next() % 1_000_000;
    if songs.len() < 3 {
        return if have.removed.is_empty() || dice.below(2) == 0 {
            Deed::NewFile(files.to_string())
        } else {
            Deed::RestoreRemoved
        };
    }
    loop {
        let deed = match dice.below(25) {
            0 | 1 if files < 60 => Deed::NewFile(files.to_string()),
            2 => Deed::Rate(dice.some(&songs, 5), dice.below(6) as u8),
            3 => Deed::Favorite(dice.some(&songs, 5), dice.below(2) == 0),
            4 | 5 => {
                let name = song(dice);
                let last = have.songs[&name]
                    .plays
                    .last()
                    .map_or(1_000_000, |play| play.0);
                Deed::Play(name, last + 1 + dice.below(500) as i64)
            }
            6 if last_play.is_some_and(|name| have.songs.contains_key(name)) => {
                Deed::Listened(last_play.unwrap().clone(), number)
            }
            7 => Deed::Resume(song(dice), (dice.below(3) > 0).then_some(number)),
            8 => {
                let title = (dice.below(3) > 0).then(|| format!("Title {number}"));
                Deed::Correct(dice.some(&songs, 4), title)
            }
            9 => Deed::NewList(format!("List {number}"), dice.some(&songs, 12)),
            10 if !have.lists.is_empty() => Deed::RenameList(list, format!("Name {number}")),
            11 if have.lists.len() > 4 => Deed::DeleteList(list),
            12 if !have.lists.is_empty() => Deed::AddTo(list, dice.some(&songs, 9)),
            13 if !have.lists.is_empty() => Deed::Replace(list, dice.some(&songs, 9)),
            14 if !have.lists.is_empty() => Deed::TakeFrom(list, places(dice)),
            15 if !have.lists.is_empty() => {
                Deed::Move(list, places(dice), dice.below(have.lists[list].1.len() + 1))
            }
            16 | 17 => {
                let queue = (dice.below(2) == 0).then(|| dice.some(&songs, 40));
                Deed::Session(queue, format!("at {number}"))
            }
            18 if dice.below(2) == 0 => Deed::Remove(dice.some(&songs, 2)),
            19 if !have.removed.is_empty() => Deed::RestoreRemoved,
            20 => Deed::Settings(1 + dice.below(9_000)),
            21 => Deed::Export,
            22 if !have.lists.is_empty() => Deed::ExportList(list),
            23 => Deed::Rescan,
            24 => Deed::BackUp(1_700_000_000 + number as i64),
            _ => continue,
        };
        return deed;
    }
}

/// Does it with the library. The lists are found by their names, which are all others.
fn carry_out(
    deed: &Deed,
    place: &Place,
    library: &Library,
    have: &Have,
) -> Result<(), LibraryError> {
    let known = ids(library);
    let of = |names: &[String]| names.iter().map(|name| known[name]).collect::<Vec<_>>();
    let list = |at: usize| {
        let lists = library.playlists();
        let found = lists.iter().find(|list| list.name == have.lists[at].0);
        found.expect("the list is there").id
    };
    let items = |id: i64, places: &[usize]| {
        let items = library.playlist_items(id);
        places
            .iter()
            .map(|at| items[*at].item_id)
            .collect::<Vec<_>>()
    };
    match deed {
        Deed::NewFile(name) => {
            place.new_file(name);
            library.rescan();
            assert!(library.wait_for_scan(TIMEOUT));
        }
        Deed::Rate(names, rating) => library.set_rating(&of(names), *rating)?,
        Deed::Favorite(names, favorite) => library.set_favorite(&of(names), *favorite)?,
        Deed::Play(name, at) => library.try_record_play(known[name], *at)?,
        Deed::Listened(name, ms) => library.try_record_listened(known[name], *ms)?,
        Deed::Resume(name, at) => library.try_set_resume_point(known[name], *at, 5)?,
        Deed::Correct(names, title) => {
            let change = Change {
                title: match title {
                    Some(title) => FieldChange::Set(title.clone()),
                    None => FieldChange::FromFile,
                },
                ..Change::default()
            };
            library.correct(&of(names), &change)?;
        }
        Deed::NewList(name, songs) => {
            library.create_playlist_with(name, &of(songs))?;
        }
        Deed::RenameList(at, name) => library.rename_playlist(list(*at), name)?,
        Deed::DeleteList(at) => library.delete_playlist(list(*at))?,
        Deed::AddTo(at, songs) => library.add_to_playlist(list(*at), &of(songs))?,
        Deed::Replace(at, songs) => {
            library.replace_playlist_items(list(*at), &of(songs))?;
        }
        Deed::TakeFrom(at, places) => {
            let id = list(*at);
            library.remove_playlist_items(id, &items(id, places))?;
        }
        Deed::Move(at, places, to) => {
            let id = list(*at);
            library.move_playlist_items(id, &items(id, places), *to)?;
        }
        Deed::Session(queue, value) => {
            let queue: Option<Vec<(u64, TrackId)>> =
                queue.as_ref().map(|songs| (1..).zip(of(songs)).collect());
            if !library.save_session(queue.as_deref(), &[("session", value)]) {
                return Err(std::io::Error::other("not saved").into());
            }
        }
        Deed::Remove(names) => library.remove_tracks(&of(names))?,
        Deed::RestoreRemoved => {
            library.restore_removed();
            assert!(library.wait_for_scan(TIMEOUT));
        }
        Deed::Settings(n) => save_json_atomic(&place.settings(), &settings_of(*n))?,
        Deed::Export => {
            library.export_data(&place.exported(), &[])?;
        }
        Deed::ExportList(at) => {
            library.export_m3u8(list(*at), &place.exported_list())?;
        }
        Deed::BackUp(now) => {
            let made = library.back_up(*now, &[])?;
            assert!(library.backups().contains(&made), "it is among the copies");
        }
        Deed::Rescan => {
            library.rescan();
            library.measure_loudness();
            for track in &library.snapshot().tracks {
                if let Some(art) = &track.art_id {
                    library.load_art_rgba(art, 64);
                }
            }
        }
    }
    Ok(())
}

/// The process that is killed (see the head of this file). Not a test by itself.
#[test]
fn worker() {
    let Some(folder) = std::env::var_os(FOLDER) else {
        return;
    };
    let place = Place(folder.into());
    let read = std::fs::read(place.0.join("have.json")).unwrap();
    let (seed, mut have): (u64, Have) = serde_json::from_slice(&read).unwrap();
    let mut dice = Dice::new(seed);
    let tell = |text: String| {
        // (Not `println!`: what a test prints is held back until it has ended.)
        let mut out = std::io::stderr().lock();
        out.write_all(format!("@{text}\n").as_bytes()).unwrap();
    };
    let (library, _) = place.open();
    library.rescan();
    assert!(library.wait_for_scan(TIMEOUT));
    let mut files = std::fs::read_dir(place.music()).unwrap().count();
    let mut last_play = None;
    loop {
        let deed = next_deed(&mut dice, &have, files, last_play.as_ref());
        tell(serde_json::to_string(&deed).unwrap());
        carry_out(&deed, &place, &library, &have).unwrap();
        tell("done".to_string());
        match &deed {
            Deed::NewFile(_) => files += 1,
            Deed::Play(name, _) => last_play = Some(name.clone()),
            // (A song that comes back is another one: nothing is told of it.)
            Deed::Remove(_) => last_play = None,
            _ => {}
        }
        have = have.after(&deed);
    }
}

/// Every file below `dir`.
fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                dirs.push(entry.path());
            } else {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Files that are something only until they have their own name.
fn half_made(place: &Place) -> Vec<PathBuf> {
    let mut files = files_below(&place.0);
    files.retain(|file| {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        !file.starts_with(place.0.join("made")) && (name.contains(".tmp") || name.contains(".part"))
    });
    files
}

#[test]
fn a_process_killed_at_any_moment_loses_nothing_that_was_done() {
    let (mut kills, mut halves, mut left, mut copies) = (0, 0, 0, 0);
    for seed in seeds(1) {
        let mut dice = Dice::new(seed);
        let dir = tempfile::tempdir().unwrap();
        let place = Place(dir.path().to_path_buf());
        for folder in ["music", "data", "cache", "out"] {
            std::fs::create_dir(place.0.join(folder)).unwrap();
        }
        let mut have = Have::default();
        for name in 0..4 {
            place.new_file(&name.to_string());
            have.songs.insert(name.to_string(), Song::default());
        }
        {
            let (library, _) = place.open();
            library.add_folder(&place.music()).unwrap();
            assert!(library.wait_for_scan(TIMEOUT));
        }
        for round in 0..10 {
            let at = |deed: Option<&Deed>| format!("seed {seed}, round {round}, during {deed:?}");
            let start = serde_json::to_vec(&(dice.next(), &have)).unwrap();
            std::fs::write(place.0.join("have.json"), start).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "worker", "--nocapture", "--test-threads", "1"])
                .env(FOLDER, &place.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut told = BufReader::new(child.stderr.take().unwrap());
            // It is killed a moment after it began with one of the first things it does.
            let mut before = dice.below(25);
            let moment = Duration::from_micros(dice.next() % [200, 2_000, 20_000][dice.below(3)]);
            let mut doing: Option<Deed> = None;
            let mut other = String::new();
            let mut take = |line: &str, have: &mut Have, doing: &mut Option<Deed>| match line
                .trim_end()
                .strip_prefix('@')
            {
                Some("done") => *have = have.after(&doing.take().unwrap()),
                Some(deed) => *doing = Some(serde_json::from_str(deed).unwrap()),
                None => other.push_str(line),
            };
            let mut line = String::new();
            while told.read_line(&mut line).unwrap() > 0 {
                take(&line, &mut have, &mut doing);
                line.clear();
                if doing.is_some() {
                    if before == 0 {
                        break;
                    }
                    before -= 1;
                }
            }
            std::thread::sleep(moment);
            let _ = child.kill();
            child.wait().unwrap();
            let mut rest = String::new();
            told.read_to_string(&mut rest).unwrap();
            for line in rest
                .split_inclusive('\n')
                .filter(|line| line.ends_with('\n'))
            {
                take(line, &mut have, &mut doing);
            }
            assert!(
                !other.contains("panicked"),
                "{}: {other}",
                at(doing.as_ref())
            );
            kills += 1;

            // The next start.
            let whole = sound(&place.0.join("data/library.db"));
            assert_eq!(whole, "ok", "{}", at(doing.as_ref()));
            let (library, report) = place.open();
            assert!(report.recovered_corrupt_db.is_none());
            library.rescan();
            assert!(library.wait_for_scan(TIMEOUT));
            // What was being done was done whole or not at all.
            let then = doing.as_ref().map(|deed| have.after(deed));
            let went = then.filter(|then| {
                let on_disk = std::fs::read_dir(place.music()).unwrap().count();
                match doing.as_ref().unwrap() {
                    Deed::NewFile(_) => on_disk == have.songs.len() + have.removed.len() + 1,
                    Deed::Remove(_) | Deed::RestoreRemoved => {
                        library.removed_count() == then.removed.len()
                    }
                    _ => true,
                }
            });
            let removed = went.as_ref().map_or(&have.removed, |then| &then.removed);
            let there = found(&place, &library, removed);
            match went {
                Some(then) if there == sorted(&then) => have = then,
                _ => {
                    let differs = difference(&there, &sorted(&have));
                    assert!(differs.is_empty(), "{}: {differs}", at(doing.as_ref()));
                }
            }
            halves += usize::from(doing.is_some());

            // Its covers are what they were made from, and what was written for the
            // listener is a whole one.
            for track in &library.snapshot().tracks {
                let art = track.art_id.as_ref().expect("a cover");
                let image = cover(&library, art);
                let (name, here) = (name_of(&track.path), &image.rgba[..3]);
                let near = |(a, b): (&u8, &u8)| a.abs_diff(*b) < 12;
                assert!(
                    here.iter().zip(&colour(&name)).all(near),
                    "{}: the cover of {name} is {here:?}",
                    at(doing.as_ref())
                );
            }
            if let Ok(bytes) = std::fs::read(place.exported()) {
                let data = oneum::library::backup::parse(&bytes);
                assert!(data.is_ok(), "{}: {data:?}", at(doing.as_ref()));
            }
            if let Ok(text) = std::fs::read_to_string(place.exported_list()) {
                assert!(text.starts_with("#EXTM3U") && text.ends_with('\n'));
            }
            for backup in library.backups() {
                copies += 1;
                assert_eq!(sound(&backup.path), "ok", "{}", at(doing.as_ref()));
            }
            library.shutdown();
            drop(library);

            // What was half made is gone some time later.
            let old = SystemTime::now() - Duration::from_secs(3600);
            let halves = half_made(&place);
            left += halves.len();
            for file in &halves {
                let file = std::fs::File::options().write(true).open(file).unwrap();
                file.set_modified(old).unwrap();
            }
            let (library, _) = place.open();
            load_json::<Settings>(&place.settings());
            // (Beside a file the listener chose the place of, that is when the next is
            // written there. Of a copy of the database, when the next is made.)
            library.export_data(&place.exported(), &[]).unwrap();
            library.back_up(1_700_000_000, &[]).unwrap();
            if let Some(list) = library.playlists().first() {
                library
                    .export_m3u8(list.id, &place.exported_list())
                    .unwrap();
            }
            drop(library);
            let still = half_made(&place);
            assert!(
                still.is_empty(),
                "{}: left for ever: {still:?}",
                at(doing.as_ref())
            );
        }
    }
    eprintln!(
        "{kills} kills, {halves} in the middle of something, {left} files half made, \
         {copies} copies of the database looked at"
    );
}

/// What SQLite says of the database at `path`: "ok", or what is wrong with it.
fn sound(path: &Path) -> String {
    let db = rusqlite::Connection::open(path).unwrap();
    db.query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap()
}

fn cover(library: &Library, art: &str) -> oneum::library::ArtImage {
    let until = std::time::Instant::now() + TIMEOUT;
    loop {
        if let Some(image) = library.load_art_rgba(art, 32) {
            return image;
        }
        assert!(std::time::Instant::now() < until, "no cover {art}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Makes writes to some of the tables fail, as a full disk or a damaged page does:
/// some of the kinds of write, to every row or to some, with what was written in the
/// transaction before taken back by SQLite itself or not.
fn refuse_writes(dice: &mut Dice, db: &rusqlite::Connection) -> Vec<String> {
    let mut tables = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let tables: Vec<String> = tables
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut made = Vec::new();
    // (Most writes go to a few of the tables; now and then all of them refuse.)
    let count = match dice.below(4) {
        0 => tables.len(),
        few => 4 * few,
    };
    for n in 0..count {
        let table = &tables[dice.below(tables.len())];
        let (kind, row) = [("INSERT", "NEW"), ("UPDATE", "NEW"), ("DELETE", "OLD")][dice.below(3)];
        let which = ["1", "1", "ROW.rowid % 2 = 0", "ROW.rowid % 3 = 0"][dice.below(4)];
        let how = ["ABORT", "ROLLBACK", "FAIL"][dice.below(3)];
        let which = which.replace("ROW", row);
        made.push(format!("{kind} of {table} where {which}: {how}"));
        db.execute_batch(&format!(
            "CREATE TRIGGER refuse_{n} BEFORE {kind} ON {table} WHEN {which} \
             BEGIN SELECT RAISE({how}, 'the disk is full'); END"
        ))
        .unwrap();
    }
    made
}

fn allow_writes(db: &rusqlite::Connection) {
    for n in 0..60 {
        db.execute_batch(&format!("DROP TRIGGER IF EXISTS refuse_{n}"))
            .unwrap();
    }
}

/// A write that the database refuses, in whatever part of whatever is done, is told,
/// and then nothing has changed: not in what is shown and not in what is there at the
/// next start.
#[test]
fn what_the_database_refuses_is_told_and_changes_nothing() {
    for seed in seeds(1) {
        let (told, done) = work_with_refusals(seed, Refusal::ByTrigger);
        eprintln!("{told} refused and told, {done} done");
    }
}

/// The same with a disk that is full: no file grows beyond where it is, or a little
/// more, so that writes break off anywhere, in the database, the settings, the covers
/// and what the listener asked to be written. (In a process of its own, as the limit
/// is the whole process's.)
#[test]
#[cfg(unix)]
fn what_a_full_disk_refuses_is_told_and_changes_nothing() {
    for seed in seeds(1) {
        let run = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "worker_on_a_full_disk", "--nocapture"])
            .env(FULL_DISK, seed.to_string())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{said}");
        eprint!("{said}");
    }
}

/// The seed of the run on a full disk; without it that worker does nothing.
#[cfg(unix)]
const FULL_DISK: &str = "ONEUM_FULL_DISK_SEED";

#[test]
#[cfg(unix)]
fn worker_on_a_full_disk() {
    let Ok(seed) = std::env::var(FULL_DISK) else {
        return;
    };
    // SAFETY: the signal is only ignored: the write that goes too far then fails, as
    // one on a full disk does.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    let (told, done) = work_with_refusals(seed.parse().unwrap(), Refusal::ByTheDisk);
    eprintln!("{told} refused and told, {done} done");
}

enum Refusal {
    /// The database refuses some of its writes.
    ByTrigger,
    /// No file may grow beyond a size.
    #[cfg(unix)]
    ByTheDisk,
}

/// Lets no file of this process grow beyond `size` (`None`: as large as it likes).
#[cfg(unix)]
fn limit_files(size: Option<u64>) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the structure is this function's own, and it is there for both calls.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
        limit.rlim_cur = size.map_or(limit.rlim_max, |size| size as libc::rlim_t);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
}

/// Does all kinds of things while writes are refused now and then, and compares what
/// is shown and what the next start would find with the model after each. Returns how
/// many things were told to have failed and how many were done.
fn work_with_refusals(seed: u64, refusal: Refusal) -> (usize, usize) {
    let (mut told, mut done) = (0, 0);
    let mut dice = Dice::new(seed);
    let dir = tempfile::tempdir().unwrap();
    let place = Place(dir.path().join("one"));
    let copy = Place(dir.path().join("two"));
    for folder in ["music", "data", "cache", "out"] {
        std::fs::create_dir_all(place.0.join(folder)).unwrap();
        std::fs::create_dir_all(copy.0.join(folder)).unwrap();
    }
    let mut have = Have::default();
    for name in 0..4 {
        place.new_file(&name.to_string());
        have.songs.insert(name.to_string(), Song::default());
    }
    let (library, _) = place.open();
    library.add_folder(&place.music()).unwrap();
    assert!(library.wait_for_scan(TIMEOUT));
    let db = rusqlite::Connection::open(place.0.join("data/library.db")).unwrap();
    db.busy_timeout(TIMEOUT).unwrap();
    let mut files = 4;
    let mut last_play = None;
    for step in 0..40 {
        let deed = next_deed(&mut dice, &have, files, last_play.as_ref());
        if let Deed::NewFile(name) = &deed {
            place.new_file(name);
        }
        let refused = match (dice.below(3), &refusal) {
            (0, _) => Vec::new(),
            (_, Refusal::ByTrigger) => refuse_writes(&mut dice, &db),
            #[cfg(unix)]
            (_, Refusal::ByTheDisk) => {
                // Where one of the files that are written ends, or a little further.
                let log = std::fs::metadata(place.0.join("data/library.db-wal"));
                let ends = [0, 1_000, 30_000, log.map_or(0, |log| log.len())];
                let size = ends[dice.below(ends.len())] + dice.next() % 20_000;
                limit_files(Some(size));
                vec![format!("nothing beyond {size} bytes")]
            }
        };
        let result = carry_out(&deed, &place, &library, &have);
        match refusal {
            Refusal::ByTrigger => allow_writes(&db),
            #[cfg(unix)]
            Refusal::ByTheDisk => limit_files(None),
        }
        let at = || format!("seed {seed}, step {step}: {deed:?}, {refused:?}: {result:?}");
        assert!(result.is_ok() || !refused.is_empty(), "{}", at());
        if matches!(deed, Deed::NewFile(_) | Deed::RestoreRemoved | Deed::Rescan) {
            // (Nobody is told of these: the next scan does what this one could not.)
            library.rescan();
            assert!(library.wait_for_scan(TIMEOUT));
        }
        if result.is_ok() {
            match &deed {
                Deed::NewFile(_) => files += 1,
                Deed::Play(name, _) => last_play = Some(name.clone()),
                Deed::Remove(_) => last_play = None,
                _ => {}
            }
            have = have.after(&deed);
            done += 1;
        } else {
            if matches!(deed, Deed::Play(..)) {
                last_play = None;
            }
            told += 1;
        }
        let shown = difference(&found(&place, &library, &have.removed), &sorted(&have));
        assert!(shown.is_empty(), "{}: shown {shown}", at());
        // (Covers are made in the background: one may be on its way.)
        let mut halves = half_made(&place);
        halves.retain(|file| !file.starts_with(place.0.join("cache")));
        assert!(halves.is_empty(), "{}: left {halves:?}", at());
        // The next start.
        let next = copy.0.join("data/library.db");
        for file in files_below(&copy.0.join("data")) {
            std::fs::remove_file(file).unwrap();
        }
        if have.settings > 0 {
            std::fs::copy(place.settings(), copy.settings()).unwrap();
        }
        db.execute("VACUUM INTO ?1", [next.to_str().unwrap()])
            .unwrap();
        let (again, _) = copy.open();
        let kept = difference(&found(&copy, &again, &have.removed), &sorted(&have));
        assert!(kept.is_empty(), "{}: kept {kept}", at());
    }
    // Once there is room again, every song has its cover.
    library.rescan();
    assert!(library.wait_for_scan(TIMEOUT));
    for track in &library.snapshot().tracks {
        cover(&library, track.art_id.as_ref().expect("a cover"));
    }
    (told, done)
}

/// What the listener and the library know of the songs, by their paths: the row
/// itself (a song whose row is made anew has lost its plays and its date).
#[cfg(unix)]
fn known(library: &Library) -> BTreeMap<PathBuf, (TrackId, u8, bool, u32, i64, String)> {
    let row = |t: &Arc<oneum::model::Track>| {
        let title = t.title.clone();
        (t.id, t.rating, t.favorite, t.play_count, t.added_at, title)
    };
    let snapshot = library.snapshot();
    let tracks = snapshot.tracks.iter();
    tracks.map(|t| (t.path.clone(), row(t))).collect()
}

/// The songs that are not in `now` as they were `before`, and the other way round.
#[cfg(unix)]
fn other_rows<T: PartialEq + std::fmt::Debug>(
    now: &BTreeMap<PathBuf, T>,
    before: &BTreeMap<PathBuf, T>,
) -> Vec<String> {
    let paths: BTreeSet<&PathBuf> = now.keys().chain(before.keys()).collect();
    paths
        .into_iter()
        .filter(|path| now.get(*path) != before.get(*path))
        .map(|path| {
            let (now, before) = (now.get(path), before.get(path));
            format!("{}: {now:?}, was {before:?}", name_of(path))
        })
        .collect()
}

/// The drive with the music, or a part of it, goes away and comes back at any moment:
/// in the middle of a scan, of measuring, of checking files, of reading covers, and
/// while the app starts and quits. No song leaves the library for it, none becomes
/// another one, and the app quits in time.
#[test]
#[cfg(unix)]
fn a_drive_that_comes_and_goes_at_any_moment_costs_nothing() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let rights = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for seed in seeds(1) {
        let mut dice = Dice::new(seed);
        let dir = tempfile::tempdir().unwrap();
        let place = Place(dir.path().to_path_buf());
        let (music, other) = (place.music(), place.0.join("other"));
        for folder in ["music", "data", "cache", "other"] {
            std::fs::create_dir(place.0.join(folder)).unwrap();
        }
        for n in 0..40 {
            place.new_file(&n.to_string());
        }
        // (Part of the collection is on another drive.)
        for n in 0..10 {
            std::fs::rename(music.join(n.to_string()), other.join(n.to_string())).unwrap();
        }
        symlink(&other, music.join("linked")).unwrap();
        let (mut library, _) = place.open();
        library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(TIMEOUT));
        let ids: Vec<TrackId> = library.snapshot().tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), 40);
        let some = |dice: &mut Dice| -> Vec<TrackId> {
            ids.iter().copied().filter(|_| dice.below(4) == 0).collect()
        };
        library.set_rating(&some(&mut dice), 4).unwrap();
        library.set_favorite(&some(&mut dice), true).unwrap();
        let list = library
            .create_playlist_with("List", &some(&mut dice))
            .unwrap();
        library.save_session(Some(&(1..).zip(some(&mut dice)).collect::<Vec<_>>()), &[]);
        for id in some(&mut dice) {
            library.try_record_play(id, 1_000_000).unwrap();
        }
        let mut have = known(&library);
        let items = library.playlist_items(list);
        let queue = library.read_queue().unwrap();

        // What is away, by how it went.
        let (gone, gone_other) = (place.0.join("music.away"), place.0.join("other.away"));
        let sub = music.join("20");
        let mut away: Option<usize> = None;
        let mut steps: Vec<String> = Vec::new();
        for _ in 0..30 {
            std::thread::sleep(Duration::from_micros(
                dice.next() % [1, 300, 3_000][dice.below(3)],
            ));
            match (dice.below(9), away) {
                (0..=2, None) => {
                    let how = dice.below(5);
                    match how {
                        0 => std::fs::rename(&music, &gone).unwrap(),
                        // The place where it was mounted stays, empty.
                        1 => {
                            std::fs::rename(&music, &gone).unwrap();
                            std::fs::create_dir(&music).unwrap();
                        }
                        2 => rights(&music, 0o000),
                        3 => rights(&sub, 0o000),
                        _ => std::fs::rename(&other, &gone_other).unwrap(),
                    }
                    steps.push(format!("away {how}"));
                    away = Some(how);
                }
                (0..=2, Some(how)) => {
                    match how {
                        0 => std::fs::rename(&gone, &music).unwrap(),
                        1 => {
                            std::fs::remove_dir(&music).unwrap();
                            std::fs::rename(&gone, &music).unwrap();
                        }
                        2 => rights(&music, 0o755),
                        3 => rights(&sub, 0o755),
                        _ => std::fs::rename(&gone_other, &other).unwrap(),
                    }
                    steps.push(format!("back {how}"));
                    away = None;
                }
                (3 | 4, _) => {
                    library.rescan();
                    steps.push("scan".into());
                }
                (5, _) => {
                    library.measure_loudness();
                    library.check_files();
                    steps.push("read".into());
                }
                (6, _) => {
                    for track in library.snapshot().tracks.iter().take(8) {
                        if let Some(art) = &track.art_id {
                            library.load_art_rgba(art, 32);
                        }
                    }
                    let id = ids[dice.below(ids.len())];
                    let rating = dice.below(6) as u8;
                    library.set_rating(&[id], rating).unwrap();
                    let row = have.values_mut().find(|row| row.0 == id).unwrap();
                    row.1 = rating;
                    steps.push("rate".into());
                }
                (7, _) => {
                    let began = std::time::Instant::now();
                    library.shutdown();
                    let took = began.elapsed();
                    assert!(
                        took < Duration::from_secs(4),
                        "seed {seed}: quit in {took:?}"
                    );
                    library = place.open().0;
                    steps.push("start".into());
                }
                _ => {
                    assert!(library.wait_for_scan(TIMEOUT));
                    steps.push("wait".into());
                }
            }
            let at = || format!("seed {seed}: {steps:?}");
            let other = other_rows(&known(&library), &have);
            assert!(other.is_empty(), "{}: {other:?}", at());
            assert_eq!(library.playlist_items(list), items, "{}", at());
            assert_eq!(library.read_queue().unwrap(), queue, "{}", at());
        }
        match away {
            Some(0) => std::fs::rename(&gone, &music).unwrap(),
            Some(1) => {
                std::fs::remove_dir(&music).unwrap();
                std::fs::rename(&gone, &music).unwrap();
            }
            Some(2) => rights(&music, 0o755),
            Some(3) => rights(&sub, 0o755),
            Some(_) => std::fs::rename(&gone_other, &other).unwrap(),
            None => {}
        }
        library.rescan();
        assert!(library.wait_for_scan(TIMEOUT));
        let other = other_rows(&known(&library), &have);
        assert!(other.is_empty(), "seed {seed}: {steps:?}: {other:?}");
        for track in &library.snapshot().tracks {
            assert!(track.available, "seed {seed}: {:?} {steps:?}", track.path);
            cover(&library, track.art_id.as_ref().expect("a cover"));
        }
    }
}
