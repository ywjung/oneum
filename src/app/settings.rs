//! User preferences (`settings.json`). Playback session state (queue, position, volume)
//! is stored separately in the library database.
use crate::audio::{
    Crossfeed, EqPreset, EqSettings, OutputSettings, PeqProfile, ReplayGainSettings,
};
use crate::i18n::LanguageChoice;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RightPanel {
    #[default]
    // "Meter" was a right-panel choice for one build, before the meter got its own deck.
    #[serde(alias = "Meter")]
    Hidden,
    Queue,
    Info,
}

/// A search that is kept under a name and shown like a playlist: its songs are whatever
/// the search finds at the moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartPlaylist {
    pub name: String,
    pub query: String,
}

/// A media server of the network that the listener added by its address: its name, and
/// where its device description is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    pub name: String,
    pub location: String,
}

/// The optional columns of song lists (title, artist, album and length are always there;
/// the format column has its own, older switch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ListColumns {
    pub year: bool,
    pub genre: bool,
    pub plays: bool,
    pub added: bool,
    pub last_played: bool,
    pub rating: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub language: LanguageChoice,
    pub theme: ThemeChoice,
    pub replaygain: ReplayGainSettings,
    /// `None` = follow the system default output device.
    pub output_device: Option<String>,
    /// Rate matching, exclusive access, memory playback (all off by default).
    pub output: OutputSettings,
    /// The equalizer as it is set (off by default).
    pub eq: EqSettings,
    /// Headphone crossfeed (off by default).
    pub crossfeed: Crossfeed,
    /// Virtual speakers for headphones (off by default; see `audio::spatial`). While
    /// they are on, they take the crossfeed's place.
    pub spatial: bool,
    /// Crossfade between songs, in seconds (0, the default: none).
    #[serde(deserialize_with = "lenient_number")]
    pub crossfade_secs: u8,
    /// Network folders the listener added (a share of a NAS): where each is and who
    /// to be there. Never a password: those are in the system's store for passwords.
    #[serde(deserialize_with = "lenient_list")]
    pub network_folders: Vec<crate::net::folders::Folder>,
    /// The ids of network folders that were taken off the list while the system's
    /// store would not remove their passwords: tried again at every start (see
    /// `net::folders::forget_passwords_left`). Ids only, never a password.
    #[serde(deserialize_with = "lenient_list")]
    pub passwords_to_forget: Vec<String>,
    /// How fast songs go, in percent of their own speed (100, the default: as they
    /// are; see `audio::pace`).
    #[serde(deserialize_with = "lenient_number")]
    pub speed_percent: u16,
    /// Parametric correction profiles that were imported (headphone corrections), in
    /// the order they were imported.
    #[serde(deserialize_with = "lenient_list")]
    pub corrections: Vec<PeqProfile>,
    /// Name of the profile that is applied; `None`: none.
    pub correction: Option<String>,
    /// Room correction: the impulse response that was imported (kept in a file of
    /// the app's own), and whether it is applied.
    pub room: Option<RoomSetting>,
    /// Radio: when the queue runs out, go on with songs like the last one (off by default).
    pub radio: bool,
    /// Lyrics are looked for on the internet for a song whose file has none that
    /// follow it (off by default: nothing is asked of the lyrics service unless the
    /// listener switches this on).
    pub online_lyrics: bool,
    /// Shuffle whole albums instead of single tracks (off by default).
    pub shuffle_by_album: bool,
    /// Shuffle with the listener's stars in mind (off by default).
    pub shuffle_by_rating: bool,
    /// Tracks of 20 minutes or more start where they were left off (on by default).
    pub resume_long_tracks: bool,
    /// The equalizer presets the user has saved, in the order they were saved.
    #[serde(deserialize_with = "lenient_list")]
    pub eq_presets: Vec<EqPreset>,
    pub show_format_column: bool,
    pub list_columns: ListColumns,
    /// Searches kept as smart playlists, in the order they were made.
    #[serde(deserialize_with = "lenient_list")]
    pub smart_playlists: Vec<SmartPlaylist>,
    /// Media servers added by their address (those found by asking the network are
    /// not kept: they are found again).
    #[serde(deserialize_with = "lenient_list")]
    pub network_servers: Vec<SavedServer>,
    pub right_panel: RightPanel,
    /// Show the VU meter deck above the player bar.
    pub show_meter: bool,
    /// Inner size of the main window in points (at a zoom of 100 %), restored at
    /// the next launch.
    pub window_size: Option<[f32; 2]>,
    /// How large everything in the window is drawn, in percent (100, the default:
    /// as designed; the keys for it are Command/Ctrl with +, − and 0).
    #[serde(deserialize_with = "lenient_number")]
    pub zoom_percent: u16,
    /// Volume to return to when un-muting.
    pub volume_before_mute: Option<f32>,
    /// Show the time left instead of the total length next to the seek bar.
    pub show_remaining_time: bool,
    /// Albums, artists, genres and playlists kept at the top of the sidebar, in the
    /// order they were pinned.
    #[serde(deserialize_with = "lenient_list")]
    pub pinned: Vec<Pin>,
}

/// Something kept at the top of the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pin {
    /// By its album key (see `library::album_key`).
    Album(u64),
    Artist(String),
    Genre(String),
    Playlist(i64),
    /// A smart playlist, by its name.
    Smart(String),
}

/// The smallest and the largest zoom that is kept.
pub const MIN_ZOOM_PERCENT: u16 = 50;
pub const MAX_ZOOM_PERCENT: u16 = 300;
/// How many things can be pinned to the sidebar.
pub const MAX_PINS: usize = 12;
/// The longest crossfade between songs that can be set, in seconds (the decode thread
/// reckons with no longer one while it does not know what follows a song).
pub const MAX_CROSSFADE_SECS: u8 = (crate::audio::feed::LONGEST_CROSSFADE_MS / 1000) as u8;

/// How many equalizer presets of the user's own are kept (the equalizer sheet offers
/// no way to save more) and how long a preset's name may be.
pub const MAX_EQ_PRESETS: usize = 40;
pub const MAX_EQ_PRESET_NAME_CHARS: usize = 32;
/// How many correction profiles are kept.
pub const MAX_CORRECTIONS: usize = 30;
/// How many smart playlists are kept, and how long their names and searches may be.
pub const MAX_SMART_PLAYLISTS: usize = 100;
/// The most media servers kept.
pub const MAX_NETWORK_SERVERS: usize = 16;
pub const MAX_SMART_NAME_CHARS: usize = 60;
pub const MAX_SMART_QUERY_CHARS: usize = 300;
/// The room correction as the settings keep it. The response itself is in a file of
/// the app's own (`AppPaths::room_file`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomSetting {
    /// What the response is called (the name of the file it came from).
    pub name: String,
    /// Whether it is applied.
    pub enabled: bool,
}

/// How long an artist or genre name kept in a pin may be.
const MAX_PIN_NAME_CHARS: usize = 300;

/// A list read one entry at a time: an entry this build cannot read (damaged, or of a
/// kind a later version added) is left out instead of costing the whole file, and with
/// it every other setting. Something that is not a list at all reads as an empty one.
fn lenient_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
        _ => Vec::new(),
    })
}

/// A whole number read for what it is worth: one too large for its place is the
/// largest that fits, and what is no such number at all is the number's zero (which
/// `sanitized` then brings into range), instead of costing the whole file.
fn lenient_number<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: TryFrom<u64> + Default + num_bound::Largest,
{
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Number(number) => match number.as_u64() {
            Some(value) => T::try_from(value).unwrap_or_else(|_| T::largest()),
            None => T::default(),
        },
        _ => T::default(),
    })
}

mod num_bound {
    /// The largest value of a number's kind.
    pub trait Largest {
        fn largest() -> Self;
    }
    impl Largest for u8 {
        fn largest() -> Self {
            u8::MAX
        }
    }
    impl Largest for u16 {
        fn largest() -> Self {
            u16::MAX
        }
    }
}

/// A name or a search as it is kept: one line, without control characters, cut at `max`.
pub fn tidy_text(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// A search as it is kept as a smart playlist: on one line, without the blanks around
/// it. `Err` with its length where it is longer than one that is kept
/// ([`MAX_SMART_QUERY_CHARS`]): a search cut short is another search (the `limit:` or
/// `sort:` at its end is gone, and the list has other songs than the search showed),
/// so it is not kept at all, and the one who asked is told. Both search fields and
/// the editor ask here. (A settings file that was damaged is another matter: what is
/// read from it is cut to the lengths that are kept.)
pub fn kept_search(text: &str) -> Result<String, usize> {
    let tidy: String = text.chars().filter(|c| !c.is_control()).collect();
    let tidy = tidy.trim();
    match tidy.chars().count() {
        length if length > MAX_SMART_QUERY_CHARS => Err(length),
        _ => Ok(tidy.to_string()),
    }
}

/// `name` with a number behind it ("Rock (2)"), for a name that is taken. No longer
/// than a name is kept ([`MAX_SMART_NAME_CHARS`]): a long name gives up its end for
/// the number. (Cut at the next start, the number would be what went, and the name
/// would be the taken one again: of two searches one would be left.)
fn numbered_name(name: &str, number: u32) -> String {
    let mark = format!(" ({number})");
    let room = MAX_SMART_NAME_CHARS.saturating_sub(mark.chars().count());
    let kept: String = name.chars().take(room).collect();
    format!("{}{mark}", kept.trim_end())
}

impl Settings {
    /// Saved searches that came with library data (`(name, search)`) join those kept
    /// here: one that is here already (the same search, under any name) is passed
    /// over, and a name that stands for another search here gets a number, the first
    /// that is free ("Rock (2)", "Rock (3)"). Returns how many were taken in.
    pub fn take_in_searches<'a>(
        &mut self,
        searches: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> usize {
        let list = &mut self.smart_playlists;
        let mut taken = 0;
        for (name, query) in searches {
            // (As they are kept: one line, of a length that is kept.)
            let wanted = tidy_text(name, MAX_SMART_NAME_CHARS);
            let query = tidy_text(query, MAX_SMART_QUERY_CHARS);
            if wanted.is_empty() || query.is_empty() {
                continue;
            }
            if list.iter().any(|own| own.query == query) {
                continue;
            }
            if list.len() >= MAX_SMART_PLAYLISTS {
                break;
            }
            let mut name = wanted.clone();
            let mut number = 1u32;
            while list.iter().any(|own| own.name == name) {
                number += 1;
                name = numbered_name(&wanted, number);
            }
            list.push(SmartPlaylist { name, query });
            taken += 1;
        }
        taken
    }

    /// Whether a smart playlist named `name` can be kept: one that is changed
    /// (`original`, still in the list) or that takes the place of one of its name
    /// always can, a new one only while there are fewer than [`MAX_SMART_PLAYLISTS`].
    pub fn smart_playlist_fits(&self, name: &str, original: Option<&str>) -> bool {
        let list = &self.smart_playlists;
        let name = tidy_text(name, MAX_SMART_NAME_CHARS);
        original.is_some_and(|old| list.iter().any(|smart| smart.name == old))
            || list.iter().any(|smart| smart.name == name)
            || list.len() < MAX_SMART_PLAYLISTS
    }

    /// Whether `name` is another smart playlist's than `original` (the one being
    /// renamed or edited, if any): saved under it, that one would be lost.
    pub fn smart_name_taken(&self, name: &str, original: Option<&str>) -> bool {
        let name = tidy_text(name, MAX_SMART_NAME_CHARS);
        original != Some(name.as_str())
            && self.smart_playlists.iter().any(|smart| smart.name == name)
    }

    /// Brings the pinned albums along when albums got other keys (`changed`: old and
    /// new, see `library::OpenReport`). Says whether a pin was changed.
    pub fn follow_album_keys(&mut self, changed: &[(u64, u64)]) -> bool {
        let mut any = false;
        for pin in &mut self.pinned {
            if let Pin::Album(key) = pin
                && let Some((_, now)) = changed.iter().find(|(before, _)| before == key)
            {
                *key = *now;
                any = true;
            }
        }
        any
    }

    /// The settings as they are used: values that a hand-edited or damaged file can
    /// hold but the app never writes are brought back into range.
    pub fn sanitized(mut self) -> Self {
        self.eq = self.eq.sanitized();
        self.speed_percent = crate::audio::pace::speed_of(self.speed_percent);
        if let Some(room) = self.room.as_mut() {
            room.name = tidy_text(&room.name, 120);
        }
        self.crossfade_secs = self.crossfade_secs.min(MAX_CROSSFADE_SECS);
        self.zoom_percent = match self.zoom_percent {
            0 => 100,
            percent => percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT),
        };
        self.eq_presets.truncate(MAX_EQ_PRESETS);
        for preset in &mut self.eq_presets {
            let values = EqSettings {
                enabled: true,
                preamp_db: preset.preamp_db,
                gains_db: preset.gains_db,
            }
            .sanitized();
            preset.preamp_db = values.preamp_db;
            preset.gains_db = values.gains_db;
            preset.name = preset
                .name
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_EQ_PRESET_NAME_CHARS)
                .collect::<String>()
                .trim()
                .to_string();
        }
        self.eq_presets.retain(|preset| !preset.name.is_empty());
        self.corrections.truncate(MAX_CORRECTIONS);
        let mut profile_names = std::collections::HashSet::new();
        self.corrections = std::mem::take(&mut self.corrections)
            .into_iter()
            .map(PeqProfile::sanitized)
            .filter(|p| !p.name.is_empty() && profile_names.insert(p.name.clone()))
            .collect();
        // A name that no profile has (imported or built in) selects nothing.
        if self.correction.as_ref().is_some_and(|name| {
            !profile_names.contains(name)
                && !crate::audio::peq::builtin_profiles()
                    .iter()
                    .any(|p| &p.name == name)
        }) {
            self.correction = None;
        }
        self.smart_playlists.truncate(MAX_SMART_PLAYLISTS);
        let mut names = std::collections::HashSet::new();
        for smart in &mut self.smart_playlists {
            smart.name = tidy_text(&smart.name, MAX_SMART_NAME_CHARS);
            smart.query = tidy_text(&smart.query, MAX_SMART_QUERY_CHARS);
        }
        // Names identify them: empty and repeated ones go.
        self.smart_playlists.retain(|smart| {
            !smart.name.is_empty() && !smart.query.is_empty() && names.insert(smart.name.clone())
        });
        // Network folders: each in shape, each id and each address once.
        let (mut ids, mut addresses) = (
            std::collections::HashSet::new(),
            std::collections::HashSet::new(),
        );
        self.network_folders = std::mem::take(&mut self.network_folders)
            .into_iter()
            .filter_map(crate::net::folders::Folder::sanitized)
            .filter(|folder| ids.insert(folder.id.clone()) && addresses.insert(folder.url.clone()))
            .take(crate::net::folders::MAX_FOLDERS)
            .collect();
        // (Ids as the app makes them, each once, not those of folders of the list.)
        let mut left = std::collections::HashSet::new();
        self.passwords_to_forget.retain(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !ids.contains(id)
                && left.insert(id.clone())
        });
        self.passwords_to_forget
            .truncate(crate::net::folders::MAX_FOLDERS);
        self.network_servers.truncate(MAX_NETWORK_SERVERS);
        let mut locations = std::collections::HashSet::new();
        for server in &mut self.network_servers {
            server.name = tidy_text(&server.name, MAX_SMART_NAME_CHARS);
        }
        // Only addresses the app would follow, each once.
        self.network_servers.retain(|server| {
            server.location.len() <= 2048
                && crate::model::http_address(std::path::Path::new(&server.location)).is_some()
                && locations.insert(server.location.clone())
        });
        let mut seen = Vec::new();
        self.pinned = std::mem::take(&mut self.pinned)
            .into_iter()
            .map(|pin| match pin {
                Pin::Artist(name) => Pin::Artist(tidy_text(&name, MAX_PIN_NAME_CHARS)),
                Pin::Genre(name) => Pin::Genre(tidy_text(&name, MAX_PIN_NAME_CHARS)),
                Pin::Smart(name) => Pin::Smart(tidy_text(&name, MAX_SMART_NAME_CHARS)),
                other => other,
            })
            .filter(|pin| {
                let empty =
                    matches!(pin, Pin::Artist(n) | Pin::Genre(n) | Pin::Smart(n) if n.is_empty());
                let new = !seen.contains(pin);
                if new {
                    seen.push(pin.clone());
                }
                !empty && new
            })
            .take(MAX_PINS)
            .collect();
        if !self.replaygain.preamp_db.is_finite() {
            self.replaygain.preamp_db = 0.0;
        }
        self.replaygain.preamp_db = self.replaygain.preamp_db.clamp(-12.0, 12.0);
        self
    }
}

impl Settings {
    /// The correction profile that is applied, if one is selected: one the user
    /// imported, or else one of those that come with the app.
    pub fn active_correction(&self) -> Option<&PeqProfile> {
        let name = self.correction.as_ref()?;
        self.corrections
            .iter()
            .find(|p| &p.name == name)
            .or_else(|| {
                crate::audio::peq::builtin_profiles()
                    .iter()
                    .find(|p| &p.name == name)
            })
    }

    /// True if the selected profile is one the user imported (and can remove).
    pub fn correction_is_imported(&self) -> bool {
        self.correction
            .as_ref()
            .is_some_and(|name| self.corrections.iter().any(|p| &p.name == name))
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: LanguageChoice::System,
            theme: ThemeChoice::System,
            replaygain: ReplayGainSettings::default(),
            output_device: None,
            output: OutputSettings::default(),
            eq: EqSettings::default(),
            crossfeed: Crossfeed::Off,
            spatial: false,
            crossfade_secs: 0,
            network_folders: Vec::new(),
            passwords_to_forget: Vec::new(),
            speed_percent: 100,
            corrections: Vec::new(),
            correction: None,
            room: None,
            radio: false,
            online_lyrics: false,
            shuffle_by_album: false,
            shuffle_by_rating: false,
            resume_long_tracks: true,
            eq_presets: Vec::new(),
            show_format_column: false,
            list_columns: ListColumns::default(),
            smart_playlists: Vec::new(),
            network_servers: Vec::new(),
            right_panel: RightPanel::Hidden,
            show_meter: false,
            window_size: None,
            zoom_percent: 100,
            volume_before_mute: None,
            show_remaining_time: false,
            pinned: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_missing_fields_fall_back_to_defaults() {
        let s: Settings =
            serde_json::from_str(r#"{"theme":"Dark","some_future_field":1}"#).expect("parses");
        assert_eq!(s.theme, ThemeChoice::Dark);
        assert_eq!(s.language, LanguageChoice::System);
        assert!(!s.show_format_column);
        // The output device is left alone unless the user asks otherwise.
        assert_eq!(s.output, OutputSettings::default());
        assert!(!s.output.touches_device() && !s.output.memory_playback);
        assert!(!s.show_meter);
        // A settings file written while the meter lived in the right panel still loads.
        let old: Settings =
            serde_json::from_str(r#"{"theme":"Light","right_panel":"Meter"}"#).expect("parses");
        assert_eq!(old.right_panel, RightPanel::Hidden);
        assert_eq!(old.theme, ThemeChoice::Light);
        // The equalizer is off and flat until the user sets it; a half-written entry
        // and saved presets load.
        assert!(!s.eq.enabled && !s.eq.is_active() && s.eq_presets.is_empty());
        assert!(
            !s.radio,
            "the queue ends where it ends unless the user asks for radio"
        );
        assert!(
            !s.online_lyrics,
            "nothing is asked of the internet unless the listener switches it on"
        );
        assert_eq!(s.crossfeed, Crossfeed::Off);
        let cf: Settings = serde_json::from_str(r#"{"crossfeed":"Medium"}"#).expect("parses");
        assert_eq!(cf.crossfeed, Crossfeed::Medium);
        // Virtual speakers: off unless the file says otherwise.
        assert!(!s.spatial && !cf.spatial);
        let on: Settings = serde_json::from_str(r#"{"spatial":true}"#).expect("parses");
        assert!(on.spatial);
        let eq: Settings = serde_json::from_str(
            r#"{"eq":{"enabled":true,"gains_db":[3,0,0,0,0,0,0,0,0,-2]},
                "eq_presets":[{"name":"내 헤드폰","preamp_db":-3,"gains_db":[3,2,1,0,0,0,0,0,1,2]}]}"#,
        )
        .expect("parses");
        assert!(eq.eq.is_active() && eq.eq.preamp_db == 0.0);
        assert_eq!((eq.eq.gains_db[0], eq.eq.gains_db[9]), (3.0, -2.0));
        assert_eq!(eq.eq_presets[0].name, "내 헤드폰");
        let again: Settings =
            serde_json::from_str(&serde_json::to_string(&eq).expect("serializes")).expect("parses");
        assert_eq!(again, eq);
        // A file edited by hand (or damaged) is brought back into range when loaded.
        let wild: Settings = serde_json::from_str(
            r#"{"eq":{"enabled":true,"preamp_db":500,"gains_db":[99,-99,0,0,0,0,0,0,0,1e30]},
                "replaygain":{"mode":"Track","preamp_db":900,"prevent_clipping":true},
                "eq_presets":[{"name":"  ","preamp_db":0,"gains_db":[0,0,0,0,0,0,0,0,0,0]},
                              {"name":"ok\nname","preamp_db":-80,"gains_db":[50,0,0,0,0,0,0,0,0,0]}]}"#,
        )
        .expect("parses");
        let wild = wild.sanitized();
        assert_eq!(wild.eq.preamp_db, 12.0);
        assert_eq!(
            (
                wild.eq.gains_db[0],
                wild.eq.gains_db[1],
                wild.eq.gains_db[9]
            ),
            (12.0, -12.0, 12.0)
        );
        assert_eq!(wild.replaygain.preamp_db, 12.0);
        assert_eq!(
            wild.eq_presets.len(),
            1,
            "a preset without a name is dropped"
        );
        assert_eq!(wild.eq_presets[0].name, "okname");
        assert_eq!(
            (wild.eq_presets[0].preamp_db, wild.eq_presets[0].gains_db[0]),
            (-12.0, 12.0)
        );
        let many = Settings {
            eq_presets: (0..100)
                .map(|i| EqPreset {
                    name: format!("p{i}"),
                    preamp_db: 0.0,
                    gains_db: [0.0; 10],
                })
                .collect(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(many.eq_presets.len(), MAX_EQ_PRESETS);
        assert_eq!(Settings::default().sanitized(), Settings::default());
        let partial: Settings =
            serde_json::from_str(r#"{"output":{"exclusive":true}}"#).expect("parses");
        assert!(partial.output.exclusive && !partial.output.match_sample_rate);
        let round: Settings =
            serde_json::from_str(&serde_json::to_string(&s).expect("serializes")).expect("parses");
        assert_eq!(round, s);
    }

    /// A new smart playlist beyond the most that are kept is refused (it would be
    /// dropped without a word); one that is changed, or takes the place of one of
    /// its name, is not.
    /// A name another smart playlist has is taken: saving under it would lose that
    /// one. A smart playlist keeps its own name, and a new one may have any free name.
    #[test]
    fn a_smart_playlist_name_another_has_is_taken() {
        let settings = Settings {
            smart_playlists: vec![
                SmartPlaylist {
                    name: "Jazz".into(),
                    query: "genre:jazz".into(),
                },
                SmartPlaylist {
                    name: "Jazz 70s".into(),
                    query: "genre:jazz year:1970-1979".into(),
                },
            ],
            ..Settings::default()
        };
        assert!(settings.smart_name_taken("Jazz", Some("Jazz 70s")));
        assert!(settings.smart_name_taken(" Jazz ", None));
        assert!(!settings.smart_name_taken("Jazz", Some("Jazz")));
        assert!(!settings.smart_name_taken("Blues", None));
        assert!(!settings.smart_name_taken("Jazz 1970s", Some("Jazz 70s")));
    }

    #[test]
    fn a_smart_playlist_beyond_the_most_kept_is_refused() {
        let mut settings = Settings {
            smart_playlists: (0..MAX_SMART_PLAYLISTS)
                .map(|n| SmartPlaylist {
                    name: format!("List {n}"),
                    query: format!("year:{}", 1900 + n),
                })
                .collect(),
            ..Settings::default()
        };
        assert!(!settings.smart_playlist_fits("New", None));
        assert!(!settings.smart_playlist_fits("New", Some("Gone")));
        assert!(settings.smart_playlist_fits("New", Some("List 3")));
        assert!(settings.smart_playlist_fits("List 4", None));
        assert!(settings.smart_playlist_fits(" List 4 ", None));
        settings.smart_playlists.pop();
        assert!(settings.smart_playlist_fits("New", None));
    }

    /// Saved searches that come in with library data stay apart after the settings
    /// are written and read again, also where their names are as long as a name may
    /// be: the number a taken name gets has to fit into what is kept of a name.
    #[test]
    fn saved_searches_that_came_in_under_one_long_name_stay_apart() {
        let long = "가".repeat(MAX_SMART_NAME_CHARS);
        let longer = format!("{long} and more");
        let came = [
            (long.as_str(), "genre:jazz"),
            (long.as_str(), "genre:rock"),
            (longer.as_str(), "genre:folk"),
            ("Short", "year:1990"),
            ("Short", "year:1991"),
        ];
        let mut s = Settings::default();
        assert_eq!(s.take_in_searches(came), 5);
        // The same file again: nothing more.
        assert_eq!(s.take_in_searches(came), 0);
        let taken = s.smart_playlists.clone();
        assert_eq!(taken[3].name, "Short");
        assert_eq!(taken[4].name, "Short (2)");
        assert_eq!(taken[0].name, long);
        // Written, and read at the next start: each is still there with its search.
        let read: Settings =
            serde_json::from_str::<Settings>(&serde_json::to_string(&s).expect("serializes"))
                .expect("parses")
                .sanitized();
        assert_eq!(read.smart_playlists, taken);
        let searches: Vec<&str> = read
            .smart_playlists
            .iter()
            .map(|smart| smart.query.as_str())
            .collect();
        assert_eq!(
            searches,
            [
                "genre:jazz",
                "genre:rock",
                "genre:folk",
                "year:1990",
                "year:1991"
            ]
        );
        // The long names gave up their ends for their numbers.
        for (smart, mark) in taken[1..3].iter().zip([" (2)", " (3)"]) {
            assert!(smart.name.ends_with(mark), "{}", smart.name);
            assert_eq!(smart.name.chars().count(), MAX_SMART_NAME_CHARS);
        }
    }

    #[test]
    fn smart_playlists_from_a_damaged_file_are_tidied() {
        let long = "x".repeat(500);
        let json = format!(
            r#"{{"smart_playlists":[
                {{"name":"  Jazz\n ","query":"genre:jazz"}},
                {{"name":"Jazz","query":"genre:bebop"}},
                {{"name":"","query":"year:1990"}},
                {{"name":"Empty","query":"  "}},
                {{"name":"{long}","query":"{long}"}}
            ],"list_columns":{{"year":true,"unknown":1}}}}"#
        );
        let s: Settings = serde_json::from_str::<Settings>(&json)
            .expect("parses")
            .sanitized();
        assert_eq!(s.smart_playlists.len(), 2);
        assert_eq!(s.smart_playlists[0].name, "Jazz");
        assert_eq!(s.smart_playlists[0].query, "genre:jazz");
        assert_eq!(
            s.smart_playlists[1].name.chars().count(),
            MAX_SMART_NAME_CHARS
        );
        assert_eq!(
            s.smart_playlists[1].query.chars().count(),
            MAX_SMART_QUERY_CHARS
        );
        assert!(s.list_columns.year && !s.list_columns.genre);
    }

    /// A search is kept as it was written or not at all: cut at the length that is
    /// kept, its end (`limit:1`) would be gone and the list another one.
    #[test]
    fn a_search_is_kept_whole_or_not_at_all() {
        let words = "genre:jazz ".repeat(26); // 286 characters
        let fits = format!("{words}limit:1");
        assert!(fits.chars().count() <= MAX_SMART_QUERY_CHARS);
        assert_eq!(kept_search(&format!("  {fits}\n ")), Ok(fits.clone()));
        let long = format!("{words}artist:\"somebody\" limit:1");
        let length = long.chars().count();
        assert!(length > MAX_SMART_QUERY_CHARS);
        assert_eq!(kept_search(&long), Err(length));
        // (What cutting did: the search that was kept had lost its end.)
        assert!(!tidy_text(&long, MAX_SMART_QUERY_CHARS).ends_with("limit:1"));
        // The length is counted in characters, after the blanks around it are gone.
        let hangul = "가".repeat(MAX_SMART_QUERY_CHARS);
        assert_eq!(kept_search(&format!(" {hangul} ")), Ok(hangul.clone()));
        assert_eq!(
            kept_search(&format!("{hangul}나")),
            Err(MAX_SMART_QUERY_CHARS + 1)
        );
        assert_eq!(kept_search("  "), Ok(String::new()));
    }

    /// The ids of folders whose passwords are still to be removed: only ids as the
    /// app makes them, each once, and none of a folder that is on the list.
    #[test]
    fn the_passwords_still_to_forget_are_ids_only() {
        let json = r#"{"network_folders":[
            {"id":"folder-1","name":"NAS","url":"https://nas.local/music/","user":"me"}],
            "passwords_to_forget":["folder-9","folder-9","../etc","","folder-1",7,"folder-8"]}"#;
        let read = |json: &str| {
            serde_json::from_str::<Settings>(json)
                .expect("parses")
                .sanitized()
        };
        assert_eq!(read(json).passwords_to_forget, ["folder-9", "folder-8"]);
        assert!(read("{}").passwords_to_forget.is_empty());
    }

    #[test]
    fn pins_from_a_damaged_file_are_tidied() {
        let json = r#"{"pinned":[
            {"Album":18446744073709551615},
            {"Artist":"  아이유\n"},
            {"Artist":"아이유"},
            {"Genre":""},
            {"Playlist":3},
            {"Smart":"Late"},
            {"Starred":1},
            "Album",
            {"Playlist":3}
        ]}"#;
        let s = serde_json::from_str::<Settings>(json)
            .expect("parses")
            .sanitized();
        assert_eq!(
            s.pinned,
            [
                Pin::Album(u64::MAX),
                Pin::Artist("아이유".into()),
                Pin::Playlist(3),
                Pin::Smart("Late".into()),
            ]
        );
        let many = format!(
            r#"{{"pinned":[{}]}}"#,
            (0..40)
                .map(|i| format!(r#"{{"Playlist":{i}}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        let s = serde_json::from_str::<Settings>(&many)
            .expect("parses")
            .sanitized();
        assert_eq!(s.pinned.len(), MAX_PINS);
    }

    #[test]
    fn correction_profiles_from_a_damaged_file_are_tidied() {
        let json = r#"{"correction":"Gone","corrections":[
            {"name":"HD 600","preamp_db":-900,"filters":[{"kind":"Peak","hz":1e12,"gain_db":99,"q":-1}]},
            {"name":"HD 600","preamp_db":0,"filters":[]},
            {"name":"","preamp_db":-3,"filters":[]}
        ]}"#;
        let s: Settings = serde_json::from_str::<Settings>(json)
            .expect("parses")
            .sanitized();
        assert_eq!(s.corrections.len(), 1);
        assert_eq!(s.corrections[0].preamp_db, -30.0);
        let f = s.corrections[0].filters[0];
        assert_eq!((f.hz, f.gain_db, f.q), (24_000.0, 30.0, 0.05));
        // The selected name has to exist.
        assert_eq!(s.correction, None);
        assert!(s.active_correction().is_none());
        let mut s = s;
        s.correction = Some("HD 600".into());
        assert_eq!(
            s.clone()
                .sanitized()
                .active_correction()
                .map(|p| p.name.as_str()),
            Some("HD 600")
        );
        assert!(s.correction_is_imported());
        // A profile that comes with the app can be selected by its name; an imported
        // one of the same name comes first.
        s.correction = Some("Sennheiser HD 800 S".into());
        let s = s.sanitized();
        let builtin = s.active_correction().expect("built in");
        assert_eq!(builtin.filters.len(), 10);
        assert!(!s.correction_is_imported());
        let mut shadowed = s.clone();
        shadowed.corrections.push(PeqProfile {
            name: "Sennheiser HD 800 S".into(),
            preamp_db: -1.0,
            filters: Vec::new(),
        });
        assert_eq!(
            shadowed.active_correction().map(|p| p.preamp_db),
            Some(-1.0)
        );
    }

    /// One entry this build cannot read (damaged, or a filter kind of a later version)
    /// costs that entry, not the whole file.
    #[test]
    fn an_entry_that_cannot_be_read_is_left_out_and_the_rest_kept() {
        let json = r#"{
            "theme": "Light",
            "smart_playlists": [{"name": "Late"}, {"name": "Good", "query": "year:2020"}],
            "corrections": [
                {"name": "Future", "preamp_db": -3.0,
                 "filters": [{"kind": "Notch", "hz": 50.0, "gain_db": 0.0, "q": 1.0}]},
                {"name": "Phones", "preamp_db": -3.0, "filters": []}
            ],
            "eq_presets": 7
        }"#;
        let s: Settings = serde_json::from_str(json).expect("still parses");
        assert_eq!(s.theme, ThemeChoice::Light);
        assert_eq!(s.smart_playlists.len(), 1);
        assert_eq!(s.smart_playlists[0].name, "Good");
        assert_eq!(s.corrections.len(), 1);
        assert_eq!(s.corrections[0].name, "Phones");
        assert!(s.eq_presets.is_empty());
    }

    /// A network folder that cannot be read, or a number too large for its place,
    /// costs itself and not the other settings (the whole file was set aside for it).
    #[test]
    fn one_setting_that_cannot_be_read_does_not_cost_the_others() {
        let file = r#"{
            "theme": "Dark",
            "network_folders": [
                {"pinned": 5},
                null,
                {"id": "folder-1", "name": "NAS", "url": "https://nas.example/music/", "user": "me", "pinned": null}
            ],
            "crossfade_secs": 300,
            "speed_percent": 70000,
            "online_lyrics": true
        }"#;
        let read: Settings = serde_json::from_str(file).expect("the file is read");
        let read = read.sanitized();
        assert_eq!(read.theme, ThemeChoice::Dark);
        assert!(read.online_lyrics);
        assert_eq!(read.network_folders.len(), 1);
        assert_eq!(read.network_folders[0].user, "me");
        assert_eq!(read.crossfade_secs, MAX_CROSSFADE_SECS);
        // (A speed that is none of those there are is the song's own.)
        assert_eq!(read.speed_percent, 100);
        // What is no number at all is the setting's default.
        let odd: Settings = serde_json::from_str(
            r#"{"crossfade_secs": "long", "speed_percent": -3, "theme": "Light"}"#,
        )
        .expect("the file is read");
        let odd = odd.sanitized();
        assert_eq!((odd.crossfade_secs, odd.speed_percent), (0, 100));
        assert_eq!(odd.theme, ThemeChoice::Light);
    }
    /// A settings file with a value this build cannot read (the word of a later
    /// version, a member of another kind) keeps everything else it holds: the
    /// playlists, presets, profiles, folders and pins that are kept in it.
    #[test]
    fn a_value_this_build_cannot_read_does_not_reset_the_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let kept = Settings {
            crossfade_secs: 5,
            radio: true,
            resume_long_tracks: false,
            smart_playlists: vec![SmartPlaylist {
                name: "새로 들인 곡".into(),
                query: "added:30d".into(),
            }],
            pinned: vec![Pin::Artist("IU".into())],
            ..Settings::default()
        };
        let mut json = serde_json::to_value(&kept).expect("serializes");
        json["theme"] = 7.into();
        json["replaygain"] = serde_json::json!({ "mode": "Loudest" });
        std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        let read: Settings = crate::storage::settings::load_json(&path);
        assert_eq!(read.crossfade_secs, 5);
        assert!(read.radio && !read.resume_long_tracks);
        assert_eq!(read.smart_playlists, kept.smart_playlists);
        assert_eq!(read.pinned, kept.pinned);
        // What could not be read is as it is in a new installation.
        let fresh = Settings::default();
        assert_eq!(read.theme, fresh.theme);
        assert_eq!(read.replaygain, fresh.replaygain);
        assert!(dir.path().join("settings.json.partial").exists());
    }
    /// The zoom that is kept is one the window can be used at; a file that says
    /// nothing of it (one of an earlier version) means 100 %.
    #[test]
    fn the_zoom_is_kept_within_what_can_be_used() {
        let read = |text: &str| serde_json::from_str::<Settings>(text).unwrap().sanitized();
        assert_eq!(read("{}").zoom_percent, 100);
        assert_eq!(read(r#"{"zoom_percent":125}"#).zoom_percent, 125);
        assert_eq!(read(r#"{"zoom_percent":0}"#).zoom_percent, 100);
        assert_eq!(
            read(r#"{"zoom_percent":20}"#).zoom_percent,
            MIN_ZOOM_PERCENT
        );
        assert_eq!(
            read(r#"{"zoom_percent":100000}"#).zoom_percent,
            MAX_ZOOM_PERCENT
        );
        assert_eq!(read(r#"{"zoom_percent":"large"}"#).zoom_percent, 100);
    }
}
