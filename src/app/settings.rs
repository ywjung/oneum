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
    /// The output devices that have sound settings of their own, in the order they
    /// were given them (see [`SoundSettings`]). Every other device plays with the
    /// shared ones.
    #[serde(deserialize_with = "lenient_list")]
    pub device_sounds: Vec<DeviceSound>,
    /// The device whose own sound settings the fields above are at the moment (`eq`,
    /// `correction`, `crossfeed`, `spatial`, `output`, the room's switch): those
    /// fields are always the settings in force, which is what the rest of the app
    /// reads and changes. `None`: they are the shared ones.
    pub sound_of: Option<String>,
    /// The shared sound settings, while the fields above are a device's own.
    pub shared_sound: Option<SoundSettings>,
}

/// The sound settings that go with an output device: what is heard differently
/// through these headphones than through those speakers. All devices share one set
/// of them unless the listener gives a device its own.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundSettings {
    pub eq: EqSettings,
    /// Name of the headphone correction profile that is applied; `None`: none.
    pub correction: Option<String>,
    pub crossfeed: Crossfeed,
    pub spatial: bool,
    /// How the device is used. (Of [`OutputSettings`], all but memory playback,
    /// which is about files and not about a device.)
    pub match_sample_rate: bool,
    pub exclusive: bool,
    pub upsample: bool,
    pub filter: crate::audio::upsample::Filter,
    /// Whether the room correction is applied (where one was imported).
    pub room: bool,
}

/// A device's own sound settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSound {
    /// The device, by the id the system gives it (the one `output_device` holds for
    /// a device that was chosen).
    pub id: String,
    /// What it was called when it was last seen (shown while it is not connected).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub sound: SoundSettings,
}

/// A correction profile that is being made or changed on screen. What it holds is
/// heard while it is edited ([`Settings::sounds`] puts it into the sound settings it
/// is made for), and the settings themselves are left as they are until it is saved:
/// given up, nothing has to be put back.
#[derive(Debug, Clone, PartialEq)]
pub struct CorrectionEdit {
    /// The name the profile is kept under, when one of the listener's own is being
    /// changed: saving replaces that one, also under a new name.
    pub original: Option<String>,
    pub profile: PeqProfile,
    /// The device whose sound it is made for (`None`: the shared settings): the one
    /// the sound went to when the editing began. The sound may go to another one
    /// before the profile is saved, and that one's settings are not what is edited.
    pub device: Option<String>,
}

/// Something kept at the top of the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pin {
    /// By its album key (see `library::album_key`).
    Album(u64),
    Artist(String),
    Genre(String),
    Composer(String),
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
/// How many devices can have sound settings of their own.
pub const MAX_DEVICE_SOUNDS: usize = 32;
/// How long a device's id and its name may be, as they are kept.
const MAX_DEVICE_ID_CHARS: usize = 512;
const MAX_DEVICE_NAME_CHARS: usize = 120;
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
                Pin::Composer(name) => Pin::Composer(tidy_text(&name, MAX_PIN_NAME_CHARS)),
                Pin::Smart(name) => Pin::Smart(tidy_text(&name, MAX_SMART_NAME_CHARS)),
                other => other,
            })
            .filter(|pin| {
                let empty =
                    matches!(pin, Pin::Artist(n) | Pin::Genre(n) | Pin::Composer(n) | Pin::Smart(n) if n.is_empty());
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
        // The devices' own sound settings: each device once, each set in shape. A
        // profile's name that no profile has selects nothing, as above.
        let known = |name: &String| {
            profile_names.contains(name)
                || crate::audio::peq::builtin_profiles()
                    .iter()
                    .any(|p| &p.name == name)
        };
        let in_shape = |mut sound: SoundSettings| {
            sound.eq = sound.eq.sanitized();
            sound.correction = sound.correction.filter(known);
            sound
        };
        let mut devices = std::collections::HashSet::new();
        self.device_sounds = std::mem::take(&mut self.device_sounds)
            .into_iter()
            .filter(|device| {
                !device.id.is_empty()
                    && device.id.chars().count() <= MAX_DEVICE_ID_CHARS
                    && !device.id.chars().any(char::is_control)
                    && devices.insert(device.id.clone())
            })
            .take(MAX_DEVICE_SOUNDS)
            .map(|device| DeviceSound {
                name: tidy_text(&device.name, MAX_DEVICE_NAME_CHARS),
                sound: in_shape(device.sound),
                id: device.id,
            })
            .collect();
        // The fields of the settings are a device's own only where that device is
        // one of the list and the shared ones were kept beside them. Anything else
        // (a file edited by hand, a list cut short) leaves them the shared ones.
        let own = self
            .sound_of
            .as_ref()
            .is_some_and(|id| devices.contains(id))
            && self.shared_sound.is_some();
        match own {
            true => self.shared_sound = self.shared_sound.take().map(in_shape),
            false => {
                self.sound_of = None;
                self.shared_sound = None;
            }
        }
        self.keep_sound();
        self
    }
}

/// The sound settings of output devices (see [`SoundSettings`]): the fields of the
/// settings are those in force, and these take them to and from where they are kept.
impl Settings {
    /// The sound settings in force.
    pub fn sound(&self) -> SoundSettings {
        SoundSettings {
            eq: self.eq,
            correction: self.correction.clone(),
            crossfeed: self.crossfeed,
            spatial: self.spatial,
            match_sample_rate: self.output.match_sample_rate,
            exclusive: self.output.exclusive,
            upsample: self.output.upsample,
            filter: self.output.filter,
            room: self.room.as_ref().is_some_and(|room| room.enabled),
        }
    }

    /// Puts `sound` in force.
    fn set_sound(&mut self, sound: &SoundSettings) {
        self.eq = sound.eq;
        self.correction = sound.correction.clone();
        self.crossfeed = sound.crossfeed;
        self.spatial = sound.spatial;
        self.output.match_sample_rate = sound.match_sample_rate;
        self.output.exclusive = sound.exclusive;
        self.output.upsample = sound.upsample;
        self.output.filter = sound.filter;
        if let Some(room) = self.room.as_mut() {
            room.enabled = sound.room;
        }
    }

    /// Writes the settings in force to where they are kept beside the fields: the
    /// entry of the device they are the own settings of. (The shared ones are kept
    /// nowhere else while they are in force.) Without a room correction no set of
    /// settings has one switched on: one that is imported later is new to them all.
    pub fn keep_sound(&mut self) {
        let now = self.sound();
        if let Some(id) = &self.sound_of
            && let Some(device) = self.device_sounds.iter_mut().find(|d| &d.id == id)
        {
            device.sound = now;
        }
        if self.room.is_none() {
            for device in &mut self.device_sounds {
                device.sound.room = false;
            }
            if let Some(shared) = self.shared_sound.as_mut() {
                shared.room = false;
            }
        }
    }

    /// The sound settings all devices share that have none of their own.
    pub fn shared_sound(&self) -> SoundSettings {
        match (&self.sound_of, &self.shared_sound) {
            (Some(_), Some(shared)) => shared.clone(),
            _ => self.sound(),
        }
    }

    /// A device's own sound settings, if it has them.
    pub fn own_sound(&self, device: &str) -> Option<SoundSettings> {
        if self.sound_of.as_deref() == Some(device) {
            return Some(self.sound());
        }
        self.device_sounds
            .iter()
            .find(|d| d.id == device)
            .map(|d| d.sound.clone())
    }

    /// Whether a device has sound settings of its own.
    pub fn has_own_sound(&self, device: &str) -> bool {
        self.device_sounds.iter().any(|d| d.id == device)
    }

    /// The sound now goes to `device` (or would, when something is played): its
    /// settings are put in force, its own where it has them and the shared ones
    /// otherwise, after those that were in force are kept where they belong. Says
    /// whether other settings are in force than before.
    pub fn follow_device(&mut self, device: &str, name: &str) -> bool {
        self.keep_sound();
        let before = self.sound();
        let name = tidy_text(name, MAX_DEVICE_NAME_CHARS);
        let own = self
            .device_sounds
            .iter_mut()
            .find(|d| d.id == device)
            .map(|entry| {
                // (A device is called what the system calls it now.)
                if !name.is_empty() {
                    entry.name = name;
                }
                entry.sound.clone()
            });
        match own {
            Some(own) => {
                if self.sound_of.as_deref() != Some(device) {
                    if self.sound_of.is_none() {
                        self.shared_sound = Some(before.clone());
                    }
                    self.sound_of = Some(device.to_string());
                    self.set_sound(&own);
                }
            }
            None => {
                if self.sound_of.take().is_some()
                    && let Some(shared) = self.shared_sound.take()
                {
                    self.set_sound(&shared);
                }
                self.shared_sound = None;
            }
        }
        self.sound() != before
    }

    /// Gives the device the sound goes to settings of its own: a copy of those in
    /// force, which stay in force and are from now on changed for this device alone.
    /// `false` when it cannot have them: there are as many as are kept
    /// ([`MAX_DEVICE_SOUNDS`]), or the device has no id to know it by.
    pub fn give_own_sound(&mut self, device: &str, name: &str) -> bool {
        // (The settings in force are this device's: whatever else they were is
        // put away first.)
        self.follow_device(device, name);
        if self.has_own_sound(device) {
            return true;
        }
        let nameable = !device.is_empty()
            && device.chars().count() <= MAX_DEVICE_ID_CHARS
            && !device.chars().any(char::is_control);
        if !nameable || self.device_sounds.len() >= MAX_DEVICE_SOUNDS {
            return false;
        }
        let now = self.sound();
        self.device_sounds.push(DeviceSound {
            id: device.to_string(),
            name: tidy_text(name, MAX_DEVICE_NAME_CHARS),
            sound: now.clone(),
        });
        self.shared_sound = Some(now);
        self.sound_of = Some(device.to_string());
        true
    }

    /// Takes a device's own sound settings away: it plays with the shared ones
    /// again. Says whether other settings are in force than before (they are when
    /// the device is the one the sound goes to and its settings were not the
    /// shared ones).
    pub fn drop_own_sound(&mut self, device: &str) -> bool {
        self.keep_sound();
        let before = self.sound();
        self.device_sounds.retain(|d| d.id != device);
        if self.sound_of.as_deref() == Some(device) {
            self.sound_of = None;
            if let Some(shared) = self.shared_sound.take() {
                self.set_sound(&shared);
            }
        }
        self.sound() != before
    }

    /// The sound settings of all devices as the player applies them: every profile
    /// looked up by its name, and `room` (the response that was imported, read from
    /// its file) for every set that has the room correction switched on. A correction
    /// that is being made on screen (`edit`) stands in the set it is made for, in
    /// place of the one that is selected there.
    pub fn sounds(
        &self,
        room: Option<&std::sync::Arc<crate::audio::room::Impulse>>,
        edit: Option<&CorrectionEdit>,
    ) -> crate::playback::Sounds {
        let profile = |name: &String| {
            self.corrections
                .iter()
                .chain(crate::audio::peq::builtin_profiles())
                .find(|p| &p.name == name)
                .cloned()
        };
        let resolved = |sound: &SoundSettings| crate::playback::Sound {
            eq: sound.eq,
            correction: sound.correction.as_ref().and_then(profile),
            crossfeed: sound.crossfeed,
            spatial: sound.spatial,
            output: OutputSettings {
                match_sample_rate: sound.match_sample_rate,
                exclusive: sound.exclusive,
                upsample: sound.upsample,
                filter: sound.filter,
                memory_playback: self.output.memory_playback,
            },
            room: room.filter(|_| sound.room && self.room.is_some()).cloned(),
        };
        let now = self.sound();
        let mut sounds = crate::playback::Sounds {
            shared: resolved(&self.shared_sound()),
            own: self
                .device_sounds
                .iter()
                .map(|device| {
                    let own = match self.sound_of.as_deref() == Some(device.id.as_str()) {
                        true => &now,
                        false => &device.sound,
                    };
                    (device.id.clone(), resolved(own))
                })
                .collect(),
        };
        if let Some(edit) = edit {
            sounds.of_mut(edit.device.as_deref()).correction =
                Some(edit.profile.clone().sanitized());
        }
        sounds
    }

    /// Whether any set of sound settings has the room correction switched on (the
    /// response is then read from its file, to be at hand for the device that
    /// wants it).
    pub fn any_sound_with_room(&self) -> bool {
        self.room.is_some()
            && (self.sound().room
                || self.shared_sound().room
                || self.device_sounds.iter().any(|d| d.sound.room))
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

    /// The set of sound settings `device` plays with, as [`Self::sound_of`] names it:
    /// its own where it has them, else the shared ones (`None`).
    fn set_of<'a>(&self, device: Option<&'a str>) -> Option<&'a str> {
        device.filter(|id| self.has_own_sound(id))
    }

    /// Begins to edit `profile` for the settings in force, on the device the sound
    /// goes to (`device`, where it is known).
    pub fn begin_correction(
        &self,
        original: Option<String>,
        profile: PeqProfile,
        device: Option<&str>,
    ) -> CorrectionEdit {
        CorrectionEdit {
            original,
            profile,
            device: self.sound_of.as_deref().or(device).map(str::to_string),
        }
    }

    /// Whether the settings in force are those `edit` is made for: only then is what
    /// is edited heard.
    pub fn edits_what_is_heard(&self, edit: &CorrectionEdit) -> bool {
        self.set_of(edit.device.as_deref()) == self.sound_of.as_deref()
    }

    /// The profile of `edit` was saved, under the name `name`: it is selected in the
    /// settings it was made for, which need not be those in force any more. One that
    /// had another name before stays selected wherever it was.
    pub fn correction_was_saved(&mut self, edit: &CorrectionEdit, name: &str) {
        if let Some(original) = edit.original.as_deref().filter(|old| *old != name) {
            self.replace_correction(original, Some(name));
        }
        let name = Some(name.to_string());
        if self.edits_what_is_heard(edit) {
            self.correction = name;
            return;
        }
        let device = edit.device.as_deref();
        match self
            .device_sounds
            .iter_mut()
            .find(|d| Some(d.id.as_str()) == device)
        {
            Some(own) => own.sound.correction = name,
            // (The shared ones, which are put away while a device's own are in force.)
            None => {
                if let Some(shared) = self.shared_sound.as_mut() {
                    shared.correction = name;
                }
            }
        }
    }

    /// The profile `old` is kept under the name `new` from now on, or (`None`) not
    /// kept any more: in every set of sound settings it is selected in, those of the
    /// devices the sound does not go to as well.
    pub fn replace_correction(&mut self, old: &str, new: Option<&str>) {
        let elsewhere = self
            .device_sounds
            .iter_mut()
            .map(|device| &mut device.sound)
            .chain(self.shared_sound.as_mut())
            .map(|sound| &mut sound.correction);
        for selected in elsewhere.chain([&mut self.correction]) {
            if selected.as_deref() == Some(old) {
                *selected = new.map(str::to_string);
            }
        }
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
            device_sounds: Vec::new(),
            sound_of: None,
            shared_sound: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings whose equalizer preamp is `preamp` dB: a set of sound settings that
    /// can be told from another.
    fn with_preamp(preamp: f32) -> Settings {
        let mut settings = Settings::default();
        settings.eq.enabled = true;
        settings.eq.preamp_db = preamp;
        settings
    }

    #[test]
    fn a_device_keeps_sound_settings_of_its_own_once_it_is_given_them() {
        let mut s = with_preamp(-1.0);
        s.crossfeed = Crossfeed::Light;
        // Nothing has its own: every device plays with what is set, as before.
        assert!(!s.follow_device("speakers", "Speakers"));
        assert!(!s.follow_device("dac", "DAC"));
        assert!(s.device_sounds.is_empty() && s.sound_of.is_none() && s.shared_sound.is_none());

        // The DAC is given its own: a copy of what is in force, nothing changes yet.
        assert!(s.give_own_sound("dac", "DAC"));
        assert_eq!((s.eq.preamp_db, s.crossfeed), (-1.0, Crossfeed::Light));
        assert_eq!(s.sound_of.as_deref(), Some("dac"));
        assert!(s.has_own_sound("dac") && !s.has_own_sound("speakers"));
        // What is changed now is the DAC's alone.
        s.eq.preamp_db = -6.0;
        s.spatial = true;
        s.output.exclusive = true;
        s.output.memory_playback = true;
        assert_eq!(s.shared_sound().eq.preamp_db, -1.0);
        assert_eq!(s.own_sound("dac").expect("has its own").eq.preamp_db, -6.0);

        // The sound goes to the speakers: the shared settings are in force again.
        assert!(s.follow_device("speakers", "Speakers"));
        assert_eq!((s.eq.preamp_db, s.spatial), (-1.0, false));
        assert!(!s.output.exclusive);
        assert!(
            s.output.memory_playback,
            "memory playback is about files, not about a device"
        );
        assert!(s.sound_of.is_none() && s.shared_sound.is_none());
        // A change there is one of the shared settings: the DAC's stay as they were.
        s.crossfeed = Crossfeed::Strong;
        assert!(s.follow_device("dac", "DAC"));
        assert_eq!((s.eq.preamp_db, s.spatial), (-6.0, true));
        assert!(s.output.exclusive);
        assert_eq!(
            s.crossfeed,
            Crossfeed::Light,
            "as it was when the copy was made"
        );
        assert_eq!(s.shared_sound().crossfeed, Crossfeed::Strong);
        // From one device with its own to another with its own.
        assert!(s.give_own_sound("dac", "DAC"), "it has them already");
        assert!(s.follow_device("speakers", "Speakers"));
        assert!(s.give_own_sound("speakers", "Speakers"));
        s.eq.preamp_db = 2.0;
        assert!(s.follow_device("dac", "DAC"));
        assert_eq!(s.eq.preamp_db, -6.0);
        assert!(s.follow_device("speakers", "Speakers"));
        assert_eq!(s.eq.preamp_db, 2.0);
        assert_eq!(s.shared_sound().eq.preamp_db, -1.0);
        // To the same device again: nothing changes.
        assert!(!s.follow_device("speakers", "Speakers"));
    }

    #[test]
    fn a_device_that_gives_up_its_own_settings_plays_with_the_shared_ones() {
        let mut s = with_preamp(-1.0);
        assert!(s.give_own_sound("dac", "DAC"));
        s.eq.preamp_db = -6.0;
        // Given up while the sound goes to it: the shared ones are in force.
        assert!(s.drop_own_sound("dac"));
        assert_eq!(s.eq.preamp_db, -1.0);
        assert!(s.device_sounds.is_empty() && s.sound_of.is_none() && s.shared_sound.is_none());
        // Given up while the sound goes elsewhere: nothing in force changes.
        assert!(s.give_own_sound("dac", "DAC"));
        s.eq.preamp_db = -6.0;
        assert!(s.follow_device("speakers", "Speakers"));
        assert!(!s.drop_own_sound("dac"));
        assert_eq!(s.eq.preamp_db, -1.0);
        assert!(
            !s.follow_device("dac", "DAC"),
            "it has no settings of its own any more"
        );
        // Own settings that are the shared ones: given up, nothing changes.
        assert!(s.give_own_sound("dac", "DAC"));
        assert!(!s.drop_own_sound("dac"));
    }

    #[test]
    fn the_devices_own_settings_survive_the_file_and_a_damaged_file() {
        let mut s = with_preamp(-1.0);
        assert!(s.give_own_sound("dac", "DAC"));
        s.eq.preamp_db = -6.0;
        // (Written while the fields are the DAC's: its entry is brought up to them.)
        s.keep_sound();
        let text = serde_json::to_string(&s).expect("serializes");
        let read: Settings = serde_json::from_str(&text).expect("parses");
        let mut read = read.sanitized();
        assert_eq!(read, s);
        assert!(read.follow_device("speakers", "Speakers"));
        assert_eq!(read.eq.preamp_db, -1.0);
        assert!(read.follow_device("dac", "DAC"));
        assert_eq!(read.eq.preamp_db, -6.0);

        // A file of a version that knew no such settings: they are the shared ones.
        let old: Settings = serde_json::from_str(r#"{"spatial":true}"#).expect("parses");
        let old = old.sanitized();
        assert!(old.device_sounds.is_empty() && old.sound_of.is_none());
        assert!(old.shared_sound().spatial);

        // A file edited by hand: a device twice, one without an id, values out of
        // range, a profile nobody has, and fields said to be the own of a device
        // that is not listed.
        let wild: Settings = serde_json::from_str(
            r#"{"sound_of":"gone","shared_sound":{"spatial":true},
                "device_sounds":[
                  {"id":"dac","name":"DAC\n one","sound":{"eq":{"enabled":true,"preamp_db":500},
                                                    "correction":"no such profile"}},
                  {"id":"dac","name":"again"},
                  {"id":"","name":"nameless"},
                  7,
                  {"id":"speakers"}]}"#,
        )
        .expect("parses");
        let wild = wild.sanitized();
        let ids: Vec<&str> = wild.device_sounds.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["dac", "speakers"]);
        assert_eq!(wild.device_sounds[0].name, "DAC one");
        assert_eq!(wild.device_sounds[0].sound.eq.preamp_db, 12.0);
        assert_eq!(wild.device_sounds[0].sound.correction, None);
        assert!(wild.sound_of.is_none() && wild.shared_sound.is_none());
        assert!(!wild.spatial, "the fields are the shared settings");

        // No more devices than are kept.
        let mut many = Settings::default();
        for n in 0..MAX_DEVICE_SOUNDS {
            assert!(many.give_own_sound(&format!("device {n}"), "Device"));
        }
        assert!(!many.give_own_sound("one too many", "Device"));
        assert!(!many.has_own_sound("one too many"));
        assert!(!many.give_own_sound("", "Nameless"));
    }

    #[test]
    fn the_player_is_given_every_devices_settings_with_their_profiles() {
        let builtin = crate::audio::peq::builtin_profiles()[0].clone();
        let mut s = with_preamp(-1.0);
        s.output.memory_playback = true;
        assert!(s.give_own_sound("dac", "DAC"));
        s.correction = Some(builtin.name.clone());
        s.output.upsample = true;
        // (Not yet written to the device's entry: what is in force is what counts.)
        let sounds = s.sounds(None, None);
        assert_eq!(sounds.shared.correction, None);
        assert!(!sounds.shared.output.upsample && sounds.shared.output.memory_playback);
        let dac = sounds.of(Some("dac"));
        assert_eq!(dac.correction.as_ref(), Some(&builtin));
        assert!(dac.output.upsample && dac.output.memory_playback);
        assert_eq!(sounds.of(Some("speakers")), &sounds.shared);
        // The same from the other side: the shared ones in force, the DAC's kept.
        assert!(s.follow_device("speakers", "Speakers"));
        assert_eq!(s.sounds(None, None), sounds);

        // The room correction goes to the sets that have it switched on, and to
        // none once it is removed.
        let room = std::sync::Arc::new(
            crate::audio::room::Impulse::from_frames("room", 48_000, &[1.0, 1.0])
                .expect("a response"),
        );
        s.room = Some(RoomSetting {
            name: "room".to_string(),
            enabled: true,
        });
        assert!(s.any_sound_with_room());
        let sounds = s.sounds(Some(&room), None);
        assert!(sounds.shared.room.is_some() && sounds.of(Some("dac")).room.is_none());
        assert!(s.follow_device("dac", "DAC"));
        assert!(
            !s.room.as_ref().expect("still imported").enabled,
            "the DAC never had it switched on"
        );
        assert!(s.any_sound_with_room(), "the shared settings have");
        s.room = None;
        s.keep_sound();
        assert!(!s.any_sound_with_room());
        assert!(s.follow_device("speakers", "Speakers") || !s.shared_sound().room);
        assert!(!s.shared_sound().room && s.sounds(Some(&room), None).shared.room.is_none());
    }

    /// A profile of the listener's own.
    fn own_profile(name: &str, preamp_db: f32) -> PeqProfile {
        PeqProfile {
            name: name.to_string(),
            preamp_db,
            filters: Vec::new(),
        }
    }

    /// What the player is told to correct the sound of `device` with, while `edit` is
    /// open: the preamp of the profile (which tells one state of a profile from
    /// another of the same name).
    fn heard(s: &Settings, edit: Option<&CorrectionEdit>, device: &str) -> Option<f32> {
        let sounds = s.sounds(None, edit);
        let profile = sounds.of(Some(device)).correction.as_ref()?;
        Some(profile.preamp_db)
    }

    /// The names of the profiles that are selected: in the shared settings, and in the
    /// DAC's own.
    fn selected(s: &Settings) -> (Option<String>, Option<String>) {
        let own = s.own_sound("dac").expect("has its own");
        (s.shared_sound().correction, own.correction)
    }

    /// While a correction is edited it is heard on the devices whose settings it is
    /// made for and on no other, whatever else of the sound settings is changed and
    /// wherever the sound goes meanwhile; given up, no trace of it is left anywhere.
    /// (It was once sent to the player beside the settings: another change of the
    /// sound put the selected profile in its place, and when the sound had gone to
    /// another device it stayed behind in the settings of the first.)
    #[test]
    fn a_correction_that_is_edited_is_heard_where_it_is_made_for_until_it_is_given_up() {
        let mut s = Settings {
            corrections: vec![own_profile("HD 600", -6.0)],
            correction: Some("HD 600".to_string()),
            ..Settings::default()
        };
        assert!(s.give_own_sound("dac", "DAC"));
        let before = s.sounds(None, None);
        let mut edit = s.begin_correction(
            Some("HD 600".to_string()),
            own_profile("HD 600", -9.0),
            Some("dac"),
        );
        assert_eq!(heard(&s, Some(&edit), "dac"), Some(-9.0));
        assert_eq!(heard(&s, Some(&edit), "speakers"), Some(-6.0));
        assert!(s.edits_what_is_heard(&edit));
        // Another sound setting is changed: what is edited is still what is heard.
        s.crossfeed = Crossfeed::Medium;
        assert_eq!(heard(&s, Some(&edit), "dac"), Some(-9.0));
        s.crossfeed = Crossfeed::Off;
        // The sound goes to the speakers, and the editing goes on.
        s.follow_device("speakers", "Speakers");
        assert!(!s.edits_what_is_heard(&edit));
        edit.profile.preamp_db = -12.0;
        assert_eq!(heard(&s, Some(&edit), "speakers"), Some(-6.0));
        assert_eq!(heard(&s, Some(&edit), "dac"), Some(-12.0));
        // Given up there: everything is as it was, on both.
        assert_eq!(s.sounds(None, None), before);
        assert_eq!(selected(&s).0.as_deref(), Some("HD 600"));
        // Back on the DAC the bands that were set are heard again.
        s.follow_device("dac", "DAC");
        assert!(s.edits_what_is_heard(&edit));
        assert_eq!(heard(&s, Some(&edit), "dac"), Some(-12.0));
        // The DAC gives its own settings up: it plays with the shared ones, and what
        // is edited on it is made for those.
        s.drop_own_sound("dac");
        assert!(s.edits_what_is_heard(&edit));
        assert_eq!(heard(&s, Some(&edit), "dac"), Some(-12.0));
        // And given some of its own again, it is edited for them alone.
        assert!(s.give_own_sound("dac", "DAC"));
        assert!(s.edits_what_is_heard(&edit));
        assert_eq!(heard(&s, Some(&edit), "dac"), Some(-12.0));
        assert_eq!(heard(&s, Some(&edit), "speakers"), Some(-6.0));
    }

    /// A profile that is saved is selected in the settings it was made for, also when
    /// the sound goes to another device by then. (It was once selected in those in
    /// force: the speakers were given the headphones' correction, for good.)
    #[test]
    fn a_saved_correction_is_selected_where_it_was_made_for() {
        let mut s = Settings::default();
        assert!(s.give_own_sound("dac", "DAC"));
        // Made on the DAC, saved while the sound goes to the speakers.
        let edit = s.begin_correction(None, own_profile("Mine", -3.0), Some("dac"));
        s.follow_device("speakers", "Speakers");
        s.corrections.push(edit.profile.clone());
        s.correction_was_saved(&edit, "Mine");
        assert_eq!(selected(&s), (None, Some("Mine".to_string())));
        assert_eq!(heard(&s, None, "speakers"), None);
        assert_eq!(heard(&s, None, "dac"), Some(-3.0));
        // The other way round: made for the shared settings, saved on the DAC.
        let edit = s.begin_correction(None, own_profile("Room", -4.0), Some("speakers"));
        s.follow_device("dac", "DAC");
        s.corrections.push(edit.profile.clone());
        s.correction_was_saved(&edit, "Room");
        assert_eq!(
            selected(&s),
            (Some("Room".to_string()), Some("Mine".to_string()))
        );
        // Where the sound went nowhere else, in the settings in force.
        let edit = s.begin_correction(None, own_profile("New", -5.0), Some("dac"));
        s.corrections.push(edit.profile.clone());
        s.correction_was_saved(&edit, "New");
        assert_eq!(s.correction.as_deref(), Some("New"));
        assert_eq!(selected(&s).0.as_deref(), Some("Room"));
    }

    /// A profile that is renamed is still the one selected wherever it was, and one
    /// that is deleted is selected nowhere. (Every device but the one the sound went
    /// to once kept the old name: it played uncorrected without a word, and forgot
    /// the correction at the next start.)
    #[test]
    fn a_renamed_correction_stays_selected_on_every_device() {
        let mut s = Settings {
            corrections: vec![own_profile("A", -6.0)],
            correction: Some("A".to_string()),
            ..Settings::default()
        };
        assert!(s.give_own_sound("dac", "DAC"));
        assert!(s.give_own_sound("amp", "Amp"));
        assert!(s.follow_device("dac", "DAC") || s.sound_of.as_deref() == Some("dac"));
        let edit = s.begin_correction(Some("A".to_string()), own_profile("B", -7.0), Some("dac"));
        s.corrections = vec![edit.profile.clone()];
        s.correction_was_saved(&edit, "B");
        for device in ["dac", "amp", "speakers"] {
            assert_eq!(heard(&s, None, device), Some(-7.0), "{device}");
        }
        s.keep_sound();
        let mut s = s.sanitized();
        for device in ["speakers", "amp", "dac"] {
            s.follow_device(device, "");
            assert_eq!(s.correction.as_deref(), Some("B"), "{device}");
        }
        // Another profile than the one that is renamed is left alone.
        s.corrections.push(own_profile("C", -1.0));
        s.correction = Some("C".to_string());
        s.replace_correction("B", Some("D"));
        assert_eq!(selected(&s), (Some("D".to_string()), Some("C".to_string())));
        // Deleted: selected nowhere.
        s.replace_correction("D", None);
        s.replace_correction("C", None);
        assert_eq!(selected(&s), (None, None));
        assert_eq!(s.own_sound("amp").expect("its own").correction, None);
    }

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
