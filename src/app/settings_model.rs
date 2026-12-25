//! The settings under random hands: whatever is set, saved and read again is what was
//! set; damage to one part of the file costs that part; and nothing the file held is
//! gone before there is a copy of it.
//!
//! Every run is made from its seed. A longer search: `ONEUM_MODEL_SEEDS=5000`.
use super::settings::*;
use crate::audio::output::OutputSettings;
use crate::audio::peq::{PeqFilter, PeqKind};
use crate::audio::{Crossfeed, EqPreset, EqSettings, PeqProfile, ReplayGainMode};
use crate::audio::{ReplayGainSettings, upsample::Filter};
use crate::i18n::LanguageChoice;
use crate::net::folders::Folder;
use crate::storage::settings::{load_json, save_json_atomic};
use crate::testing::Noise;

fn seeds(usual: u64) -> std::ops::RangeInclusive<u64> {
    1..=std::env::var("ONEUM_MODEL_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(usual)
}

fn yes(noise: &mut Noise) -> bool {
    noise.below(2) == 0
}

fn text(noise: &mut Noise) -> String {
    const PIECES: [&str; 16] = [
        "a",
        "B",
        " ",
        "7",
        "\"",
        "\\",
        "\n",
        "\t",
        "é",
        "e\u{301}",
        "한글",
        "🎵",
        "\u{0}",
        "\u{feff}",
        "long long name ",
        "</x>",
    ];
    let count = match noise.below(12) {
        0 => 400,
        _ => noise.below(6),
    };
    noise.text(&PIECES, count)
}

fn some_text(noise: &mut Noise) -> Option<String> {
    yes(noise).then(|| text(noise))
}

fn number(noise: &mut Noise) -> f32 {
    match noise.below(12) {
        0 => f32::from_bits((noise.next() >> 32) as u32),
        1 => 0.0,
        2 => -0.0,
        3 => 1e30,
        _ => (noise.below(400_000) as f32 - 200_000.0) / 7000.0,
    }
}

fn pick<T: Clone>(noise: &mut Noise, from: &[T]) -> T {
    from[noise.below(from.len())].clone()
}

fn list<T>(noise: &mut Noise, most: usize, mut one: impl FnMut(&mut Noise) -> T) -> Vec<T> {
    let count = match noise.below(10) {
        0 => most + 5,
        _ => noise.below(5),
    };
    (0..count).map(|_| one(noise)).collect()
}

fn eq(noise: &mut Noise) -> EqSettings {
    let mut eq = EqSettings {
        enabled: yes(noise),
        preamp_db: number(noise),
        ..EqSettings::default()
    };
    for gain in &mut eq.gains_db {
        *gain = number(noise);
    }
    eq
}

/// The name of a profile: one of the listener's, one that comes with the app, or
/// one there is none of.
fn profile_name(noise: &mut Noise) -> String {
    match noise.below(3) {
        0 => crate::audio::peq::builtin_profiles()[noise.below(5)]
            .name
            .clone(),
        1 => text(noise),
        _ => pick(noise, &["one", "two", "three"]).to_string(),
    }
}

fn profile(noise: &mut Noise) -> PeqProfile {
    PeqProfile {
        name: profile_name(noise),
        preamp_db: number(noise),
        filters: list(noise, 3, |noise| PeqFilter {
            kind: pick(
                noise,
                &[PeqKind::Peak, PeqKind::LowShelf, PeqKind::HighShelf],
            ),
            hz: number(noise) * 300.0,
            gain_db: number(noise),
            q: number(noise),
        }),
    }
}

fn device_id(noise: &mut Noise) -> String {
    match noise.below(8) {
        0 => text(noise),
        _ => pick(noise, &["dac", "speakers", "헤드폰", "amp"]).to_string(),
    }
}

const CROSSFEEDS: [Crossfeed; 4] = [
    Crossfeed::Off,
    Crossfeed::Light,
    Crossfeed::Medium,
    Crossfeed::Strong,
];
const FILTERS: [Filter; 3] = [Filter::Sharp, Filter::Slow, Filter::Minimum];

fn sound(noise: &mut Noise) -> SoundSettings {
    SoundSettings {
        eq: eq(noise),
        correction: yes(noise).then(|| profile_name(noise)),
        crossfeed: pick(noise, &CROSSFEEDS),
        spatial: yes(noise),
        match_sample_rate: yes(noise),
        exclusive: yes(noise),
        upsample: yes(noise),
        filter: pick(noise, &FILTERS),
        room: yes(noise),
    }
}

/// Settings of which every field may be anything (written out whole: a field that is
/// added has to be added here).
fn any_settings(noise: &mut Noise) -> Settings {
    Settings {
        language: pick(
            noise,
            &[
                LanguageChoice::System,
                LanguageChoice::Korean,
                LanguageChoice::English,
            ],
        ),
        theme: pick(
            noise,
            &[ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark],
        ),
        replaygain: ReplayGainSettings {
            mode: pick(
                noise,
                &[
                    ReplayGainMode::Off,
                    ReplayGainMode::Track,
                    ReplayGainMode::Album,
                ],
            ),
            preamp_db: number(noise),
            prevent_clipping: yes(noise),
        },
        output_device: some_text(noise),
        output: OutputSettings {
            match_sample_rate: yes(noise),
            exclusive: yes(noise),
            memory_playback: yes(noise),
            upsample: yes(noise),
            filter: pick(noise, &FILTERS),
        },
        eq: eq(noise),
        crossfeed: pick(noise, &CROSSFEEDS),
        spatial: yes(noise),
        crossfade_secs: noise.next() as u8,
        network_folders: list(noise, 32, |noise| Folder {
            id: format!("folder-{}", noise.below(40)),
            name: text(noise),
            url: format!("https://nas{}.example/a%20b/", noise.below(40)),
            user: text(noise),
            pinned: yes(noise).then(|| "aB".repeat(31 + noise.below(2))),
        }),
        passwords_to_forget: list(noise, 32, |noise| format!("folder-{}", noise.below(80))),
        speed_percent: noise.below(300) as u16,
        corrections: list(noise, 4, profile),
        correction: yes(noise).then(|| profile_name(noise)),
        room: yes(noise).then(|| RoomSetting {
            name: text(noise),
            enabled: yes(noise),
        }),
        radio: yes(noise),
        online_lyrics: yes(noise),
        shuffle_by_album: yes(noise),
        shuffle_by_rating: yes(noise),
        resume_long_tracks: yes(noise),
        eq_presets: list(noise, MAX_EQ_PRESETS, |noise| {
            let eq = eq(noise);
            EqPreset {
                name: text(noise),
                preamp_db: eq.preamp_db,
                gains_db: eq.gains_db,
            }
        }),
        show_format_column: yes(noise),
        list_columns: ListColumns {
            year: yes(noise),
            genre: yes(noise),
            plays: yes(noise),
            added: yes(noise),
            last_played: yes(noise),
            rating: yes(noise),
        },
        smart_playlists: list(noise, MAX_SMART_PLAYLISTS, |noise| SmartPlaylist {
            name: text(noise),
            query: text(noise),
        }),
        network_servers: list(noise, MAX_NETWORK_SERVERS, |noise| SavedServer {
            name: text(noise),
            location: format!("http://10.0.0.{}:80/{}", noise.below(99), text(noise)),
        }),
        right_panel: pick(
            noise,
            &[RightPanel::Hidden, RightPanel::Queue, RightPanel::Info],
        ),
        show_meter: yes(noise),
        window_size: yes(noise).then(|| [number(noise), number(noise)]),
        zoom_percent: noise.next() as u16 >> noise.below(16),
        volume_before_mute: yes(noise).then(|| number(noise)),
        show_remaining_time: yes(noise),
        pinned: list(noise, MAX_PINS, |noise| match noise.below(6) {
            0 => Pin::Album(noise.next()),
            1 => Pin::Artist(text(noise)),
            2 => Pin::Genre(text(noise)),
            3 => Pin::Composer(text(noise)),
            4 => Pin::Playlist(noise.next() as i64),
            _ => Pin::Smart(text(noise)),
        }),
        device_sounds: list(noise, 4, |noise| DeviceSound {
            id: device_id(noise),
            name: text(noise),
            sound: sound(noise),
        }),
        sound_of: yes(noise).then(|| device_id(noise)),
        shared_sound: yes(noise).then(|| sound(noise)),
    }
}

/// [`any_settings`] as the app has them.
fn set_by_someone(noise: &mut Noise) -> Settings {
    let set = any_settings(noise).sanitized();
    // (What is no number is written as nothing: neither is ever set.)
    Settings {
        window_size: set
            .window_size
            .filter(|size| size.iter().all(|n| n.is_finite())),
        volume_before_mute: set.volume_before_mute.filter(|n| n.is_finite()),
        ..set
    }
}

/// Everything that is set is there after the next start, to the last digit; and what
/// has been brought into range once stays as it is.
#[test]
fn whatever_is_set_is_read_back_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    for seed in seeds(60) {
        let mut noise = Noise::new(seed);
        let set = set_by_someone(&mut noise);
        save_json_atomic(&path, &set).unwrap();
        let read: Settings = load_json(&path);
        assert!(read == set, "seed {seed}: {}", difference(&read, &set));
        let read = read.sanitized();
        assert!(
            read == set,
            "seed {seed}, brought into range: {}",
            difference(&read, &set)
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "seed {seed}"
        );
    }
}

/// The members two settings differ in.
fn difference(a: &Settings, b: &Settings) -> String {
    let (a, b) = (
        serde_json::to_value(a).unwrap(),
        serde_json::to_value(b).unwrap(),
    );
    let (a, b) = (a.as_object().unwrap(), b.as_object().unwrap());
    a.iter()
        .filter(|(name, value)| b.get(*name) != Some(value))
        .map(|(name, value)| format!("{name}: {value} and not {:?}\n", b.get(name)))
        .collect()
}

/// A file with a member that is something else than it was (written by another
/// version, or damaged) costs that member, or what is damaged of it, and no other.
#[test]
fn a_member_that_is_something_else_costs_itself_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    for seed in seeds(60) {
        let mut noise = Noise::new(seed);
        let set = set_by_someone(&mut noise);
        let mut file = serde_json::to_value(&set).unwrap();
        let names: Vec<String> = file.as_object().unwrap().keys().cloned().collect();
        let mut changed = Vec::new();
        for _ in 0..1 + noise.below(3) {
            let name = pick(&mut noise, &names);
            let odd = [
                serde_json::json!(null),
                serde_json::json!(-1),
                serde_json::json!(1e300),
                serde_json::json!("Newer"),
                serde_json::json!([1, null, {"id": 7}, "x"]),
                serde_json::json!({"mode": "Newest", "name": ["x"]}),
                serde_json::json!(true),
            ];
            file[&name] = pick(&mut noise, &odd);
            changed.push(name);
        }
        if yes(&mut noise) {
            file["of_a_later_version"] = serde_json::json!({"a": [1, 2]});
        }
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let read: Settings = load_json(&path);
        let (read, was) = (
            serde_json::to_value(&read).unwrap(),
            serde_json::to_value(&set).unwrap(),
        );
        for name in names.iter().filter(|name| !changed.contains(name)) {
            assert_eq!(
                read[name], was[name],
                "seed {seed}: {name} beside {changed:?}"
            );
        }
        // (And what it is brought into range to is in range.)
        let used = serde_json::from_value::<Settings>(read)
            .unwrap()
            .sanitized();
        assert!(used.clone().sanitized() == used, "seed {seed}: {changed:?}");
    }
}

/// Whatever became of the file: what it held is still there, in its place or beside
/// it, after it was read and the next settings were saved over it.
#[test]
fn a_damaged_file_is_kept_until_the_listener_throws_it_away() {
    for seed in seeds(60) {
        let mut noise = Noise::new(seed);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let set = set_by_someone(&mut noise);
        let good = serde_json::to_vec_pretty(&set).unwrap();
        let bad = noise.damaged(&good);
        std::fs::write(&path, &bad).unwrap();
        let read = load_json::<Settings>(&path).sanitized();
        save_json_atomic(&path, &read).unwrap();
        assert!(load_json::<Settings>(&path) == read, "seed {seed}");
        // (Damage that leaves every value what a value of its kind can be is not
        // seen: those are the settings then.)
        let whole = serde_json::from_slice::<Settings>(&bad).is_ok();
        let kept = std::fs::read_dir(dir.path())
            .unwrap()
            .any(|file| std::fs::read(file.unwrap().path()).unwrap() == bad);
        assert!(whole || kept, "seed {seed}: what the file held is gone");
    }
}

/// The sound settings of a few devices against a plain table of them: whatever is
/// changed, wherever the sound goes, and however often the app is started anew in
/// between, every device has what it was given last.
#[test]
fn every_device_keeps_its_own_sound() {
    use std::collections::HashMap;
    const DEVICES: [&str; 4] = ["dac", "speakers", "헤드폰", "amp"];
    for seed in seeds(60) {
        let mut noise = Noise::new(seed);
        let mut settings = Settings {
            corrections: ["one", "two"]
                .map(|name| PeqProfile {
                    name: name.to_string(),
                    ..PeqProfile::default()
                })
                .to_vec(),
            room: Some(RoomSetting::default()),
            ..Settings::default()
        }
        .sanitized();
        let mut shared = settings.sound();
        let mut own: HashMap<&str, SoundSettings> = HashMap::new();
        let mut on = DEVICES[0];
        settings.follow_device(on, on);
        for step in 0..60 {
            let did = noise.below(7);
            match did {
                0 | 1 => {
                    on = pick(&mut noise, &DEVICES);
                    settings.follow_device(on, on);
                }
                2 => {
                    assert!(settings.give_own_sound(on, on));
                    own.entry(on).or_insert_with(|| shared.clone());
                }
                3 => {
                    let device = pick(&mut noise, &DEVICES);
                    settings.drop_own_sound(device);
                    own.remove(device);
                }
                4 => {
                    // Started anew.
                    settings.keep_sound();
                    let file = serde_json::to_string(&settings).unwrap();
                    settings = serde_json::from_str::<Settings>(&file).unwrap().sanitized();
                    settings.follow_device(on, on);
                }
                _ => {
                    // A control is moved: it is that of the settings in force.
                    let now = own.get_mut(on).unwrap_or(&mut shared);
                    match noise.below(6) {
                        0 => {
                            settings.eq = eq(&mut noise).sanitized();
                            now.eq = settings.eq;
                        }
                        1 => {
                            settings.correction =
                                pick(&mut noise, &[None, Some("one"), Some("two")])
                                    .map(str::to_string);
                            now.correction = settings.correction.clone();
                        }
                        2 => {
                            settings.crossfeed = pick(&mut noise, &CROSSFEEDS);
                            now.crossfeed = settings.crossfeed;
                        }
                        3 => {
                            settings.spatial = !settings.spatial;
                            now.spatial = settings.spatial;
                        }
                        4 => {
                            settings.output.upsample = !settings.output.upsample;
                            settings.output.filter = pick(&mut noise, &FILTERS);
                            now.upsample = settings.output.upsample;
                            now.filter = settings.output.filter;
                        }
                        _ => {
                            let room = settings.room.as_mut().unwrap();
                            room.enabled = !room.enabled;
                            now.room = room.enabled;
                        }
                    }
                }
            }
            let at = || format!("seed {seed}, step {step} ({did}), on {on}");
            assert_eq!(
                &settings.sound(),
                own.get(on).unwrap_or(&shared),
                "{}",
                at()
            );
            assert_eq!(settings.shared_sound(), shared, "{}", at());
            for device in DEVICES {
                assert_eq!(
                    settings.own_sound(device).as_ref(),
                    own.get(device),
                    "{}",
                    at()
                );
            }
        }
    }
}
