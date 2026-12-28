//! Application start-up, wiring and shutdown.
#[cfg(test)]
pub(crate) mod headless;
pub mod host;
#[cfg(test)]
mod hostile;
#[cfg(any(target_os = "ios", test))]
pub mod intents;
pub mod keep;
pub mod logging;
pub mod panics;
pub mod paths;
pub mod relaunch;
pub mod settings;
#[cfg(test)]
mod settings_model;

use crate::i18n::Lang;
use crate::library::{Library, LibraryPaths, OpenReport};
use crate::platform::nowplaying::{MediaSession, NowPlayingInfo, RemoteCommand};
use crate::platform::{self, app_hooks};
use crate::playback::{self, Command, PlayState, PlayerConfig, PlayerHandle};
use paths::AppPaths;
use settings::Settings;
#[cfg(not(target_os = "android"))]
use std::cell::RefCell;
use std::sync::{Arc, Mutex, OnceLock};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// When this program was built, as "2026-11-16 00:52 UTC" (see build.rs): it tells two
/// builds of one version apart.
pub const BUILT: &str = env!("ONEUM_BUILT");
/// How long quitting waits for the player thread (a format switch back on a slow DAC
/// can take a few seconds).
const SHUTDOWN_PATIENCE: std::time::Duration = std::time::Duration::from_secs(8);

/// Waits for `thread` to finish, but not longer than `patience`. Returns whether it did;
/// a thread that did not is left to itself.
pub fn join_within(thread: std::thread::JoinHandle<()>, patience: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + patience;
    while !thread.is_finished() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = thread.join();
    true
}
/// Remote "play" commands arriving this soon after launch are not user intent.
const LAUNCH_GUARD: std::time::Duration = std::time::Duration::from_secs(3);

/// Handles shared by the UI and the platform callbacks.
pub struct Core {
    pub library: Arc<Library>,
    pub player: PlayerHandle,
    pub paths: AppPaths,
    player_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Wakes the UI (set once the egui context exists).
    repaint: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Settings the UI changed and has not handed to its writer yet (it waits a
    /// moment so that a slider on its way is not written at every step).
    unsaved_settings: Mutex<Option<Settings>>,
    told_song: ToldSong,
}

impl Core {
    pub fn set_repaint(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.repaint.set(Box::new(f));
    }

    pub fn request_repaint(&self) {
        if let Some(f) = self.repaint.get() {
            f();
        }
    }

    /// The UI says which settings it still has to save (`None`: none, they are on
    /// their way to the file or in it).
    pub fn note_unsaved_settings(&self, settings: Option<&Settings>) {
        let mut unsaved = self
            .unsaved_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Called every frame while a control is moved: copied only when it differs.
        if unsaved.as_ref() != settings {
            *unsaved = settings.cloned();
        }
    }

    /// Writes the settings the UI has not saved yet, if there are any. For the moment
    /// a phone's app leaves the screen: it may be ended there without another frame.
    pub fn save_unsaved_settings(&self) {
        let unsaved = self
            .unsaved_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(settings) = unsaved
            && let Err(error) =
                crate::storage::settings::save_json_atomic(&self.paths.settings_file(), &settings)
        {
            tracing::warn!("could not save the settings on leaving the screen: {error}");
        }
    }

    /// What the system's Now Playing display should show.
    /// What the system's Now Playing display is to say, and of which song.
    fn now_playing(&self) -> Option<(NowPlayingInfo, Arc<crate::model::Track>)> {
        let snap = self.player.snapshot();
        let current = snap.current?;
        let track = self.library.track(current.track_id)?;
        let info = NowPlayingInfo {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            duration_s: current.duration_ms as f64 / 1000.0,
            position_s: snap.position_now_ms() as f64 / 1000.0,
            playing: matches!(
                snap.state,
                PlayState::Playing | PlayState::Loading | PlayState::Seeking
            ),
            rate: f64::from(snap.speed_percent) / 100.0,
            art_path: track
                .art_id
                .as_deref()
                .map(|id| self.library.art_path(id))
                .filter(|p| p.exists()),
        };
        Some((info, track))
    }

    /// Saves state and stops background work. Safe to call more than once.
    pub fn shutdown(&self) {
        self.player.send(Command::Shutdown);
        let thread = self.player_thread.lock().ok().and_then(|mut t| t.take());
        // The player thread saves the session and gives the output device back, which
        // takes a moment. It is not waited for without end: a thread stuck in a device
        // driver that has hung would keep the app from ever quitting.
        if let Some(thread) = thread
            && !join_within(thread, SHUTDOWN_PATIENCE)
        {
            tracing::error!("the player thread did not stop; quitting without it");
        }
        self.library.shutdown();
    }
}

#[cfg(not(target_os = "android"))]
thread_local! {
    /// Main-thread-only media session (Objective-C objects are not `Send`).
    static MEDIA: RefCell<Option<MediaSession>> = const { RefCell::new(None) };
}

/// Keeps the media session (or drops it, with `None`). Main thread.
#[cfg(not(target_os = "android"))]
fn set_media(session: Option<MediaSession>) {
    MEDIA.with(|media| *media.borrow_mut() = session);
}

/// Tells the media session what plays. Any thread: it is done on the main one.
#[cfg(not(target_os = "android"))]
fn update_media(info: Option<platform::nowplaying::NowPlayingInfo>) {
    platform::run_on_main(move || {
        MEDIA.with(|media| {
            if let Some(session) = media.borrow_mut().as_mut() {
                session.update(info.as_ref());
            }
        });
    });
}

/// On Android the session lives in Java and is bound to no thread of the app's. (The
/// thread that draws does not run while the app is off screen, which is when the
/// session matters most.)
#[cfg(target_os = "android")]
static MEDIA: std::sync::Mutex<Option<MediaSession>> = std::sync::Mutex::new(None);

#[cfg(target_os = "android")]
fn set_media(session: Option<MediaSession>) {
    *MEDIA
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
}

#[cfg(target_os = "android")]
fn update_media(info: Option<platform::nowplaying::NowPlayingInfo>) {
    if let Some(session) = MEDIA
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        session.update(info.as_ref());
    }
}

/// The song as the system's Now Playing display was last told of it (none: it was told
/// nothing, or that nothing plays).
#[derive(Default)]
struct ToldSong(Mutex<Option<Arc<crate::model::Track>>>);

impl ToldSong {
    fn song(&self) -> std::sync::MutexGuard<'_, Option<Arc<crate::model::Track>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The display is told of `song`.
    fn tell(&self, song: Option<Arc<crate::model::Track>>) {
        *self.song() = song;
    }

    /// Whether the display calls `song`, which plays, something else than it is called
    /// now. (Not where it was told of another song: the player tells it of this one.)
    fn is_out_of_date(&self, song: Option<&crate::model::Track>) -> bool {
        is_called_otherwise(self.song().as_deref(), song)
    }
}

/// Whether what the system's Now Playing display says of a song is out of date: `song` is
/// the one that was there `before`, under another title, artist, album or cover.
fn is_called_otherwise(
    before: Option<&crate::model::Track>,
    song: Option<&crate::model::Track>,
) -> bool {
    let (Some(before), Some(song)) = (before, song) else {
        return false;
    };
    let shown = |track: &crate::model::Track| {
        (
            track.title.clone(),
            track.artist.clone(),
            track.album.clone(),
            track.art_id.clone(),
        )
    };
    !std::ptr::eq(before, song) && before.id == song.id && shown(before) != shown(song)
}

/// Pushes the current playback state to the system. Any thread.
fn refresh_now_playing(core: &Arc<Core>) {
    // Until something has actually been played in this run, stay out of the system's
    // Now Playing slot: merely launching OnEum (with a restored, paused session) must not
    // take the media keys away from another app that is playing.
    static ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let (info, song) = core.now_playing().unzip();
    if info.as_ref().is_some_and(|i| i.playing) {
        ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if !ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    core.told_song.tell(song);
    // The home and lock screen widgets of an iPhone show the song too (Android's are
    // told by the Java side, where its media session is).
    #[cfg(target_os = "ios")]
    platform::ios::widget::update(info.as_ref());
    let cover = info.as_ref().and_then(|info| info.art_path.clone());
    update_media(info);
    // What was told reads the cover's file by itself, when it pleases: the library
    // keeps a file it handed out until it hears here that the player has moved on.
    core.library.art_told(cover.as_deref());
}

/// Registers media keys / Control Center commands. Main thread, after launch.
pub fn install_media_session(core: &Arc<Core>) {
    // Verification runs can opt out so they never take over the user's media keys.
    // (The tests that drive the whole app always do.)
    if cfg!(test) || std::env::var_os("ONEUM_NO_MEDIA_SESSION").is_some() {
        return;
    }
    let player = core.player.clone();
    let started = std::time::Instant::now();
    let session = MediaSession::install(move |command| {
        tracing::info!(?command, "remote command");
        // The system may replay a "play" to an app that was playing when it last quit.
        // Launching must never start sound on its own, so start commands are ignored
        // for a moment after start-up; everything else is always honoured.
        let starts_playback = matches!(command, RemoteCommand::Play | RemoteCommand::Toggle);
        if starts_playback && started.elapsed() < LAUNCH_GUARD {
            tracing::info!("ignored: within the launch guard period");
            return;
        }
        player.send(match command {
            RemoteCommand::Play => Command::Play,
            RemoteCommand::Pause => Command::Pause,
            RemoteCommand::Toggle => Command::TogglePlayPause,
            RemoteCommand::Stop => Command::Stop,
            RemoteCommand::Next => Command::Next,
            RemoteCommand::Previous => Command::Previous,
            RemoteCommand::Seek(seconds) => Command::SeekTo((seconds * 1000.0) as u64),
        });
    });
    set_media(Some(session));
    refresh_now_playing(core);
}

/// Unregisters the media session. Main thread.
pub fn remove_media_session() {
    set_media(None);
    // The widgets of an iPhone would go on saying that a song plays.
    #[cfg(target_os = "ios")]
    platform::ios::widget::app_ending();
}

pub struct Startup {
    pub core: Arc<Core>,
    pub settings: Settings,
    /// The room correction was switched on, and what was kept of it could not be
    /// read: it is off now, and the listener is to be told.
    pub room_lost: bool,
    /// The response of the room correction, where a set of sound settings has it
    /// switched on: read once, and the same one wherever it is applied.
    pub room: Option<Arc<crate::audio::room::Impulse>>,
    pub open_report: OpenReport,
    pub lang: Lang,
    pub system_prefers_korean: bool,
}

static PROCESS_START: OnceLock<std::time::Instant> = OnceLock::new();

/// Time since `start()` was entered (close to process start).
pub fn process_uptime() -> std::time::Duration {
    PROCESS_START
        .get()
        .map_or(std::time::Duration::ZERO, |t| t.elapsed())
}

/// Where the log lives, in a form fit for an error dialog (no user name in the common case).
pub fn log_dir_hint() -> String {
    match std::env::var_os("ONEUM_DATA_DIR").filter(|v| !v.is_empty()) {
        Some(root) => std::path::PathBuf::from(root)
            .join("logs")
            .display()
            .to_string(),
        None if cfg!(windows) => "%LOCALAPPDATA%\\OnEum\\Logs".to_string(),
        None => "~/Library/Logs/OnEum".to_string(),
    }
}

/// Of `files`, those that are the app's own copies (in `copies`, the folder it keeps
/// them in): the songs they were made for have left the library, and nothing else
/// would ever remove them. No file anywhere else is touched, whatever is passed in.
pub fn delete_own_copies(copies: &std::path::Path, files: &[std::path::PathBuf]) {
    // Compared as the library names the folders: a phone's app folder is reached
    // through a link, and the library keeps the files under the name behind it (and in
    // the plain form of the path, where the system has another one for the same file).
    let Ok(copies) = crate::library::resolved(copies) else {
        return;
    };
    for file in files {
        let own = file
            .parent()
            .and_then(|folder| crate::library::resolved(folder).ok())
            .is_some_and(|folder| folder == copies);
        if !own {
            continue;
        }
        if let Err(error) = std::fs::remove_file(file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("a copy the app made could not be removed: {error}");
        }
    }
}

/// What the last panic was (its message and where it happened), as the panic hooks
/// tell it: for code that catches a panic and wants to say what it was.
static LAST_PANIC: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Called by the panic hooks.
pub fn note_panic(what: String) {
    *LAST_PANIC.lock().unwrap_or_else(|p| p.into_inner()) = Some(what);
}

/// The last panic of this run, if there was one.
pub fn last_panic() -> Option<String> {
    LAST_PANIC.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Removes the app's own copies (files directly in `copies`) that are not to be kept
/// (`keep`) and are older than `spare`. A newer one is left alone: it may be on its
/// way into the library.
fn sweep_own_copies(
    copies: &std::path::Path,
    keep: impl Fn(&std::path::Path) -> bool,
    spare: std::time::Duration,
) {
    let Ok(copies) = crate::library::resolved(copies) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&copies) else {
        return;
    };
    for entry in entries.flatten() {
        let file = copies.join(entry.file_name());
        let old_file = entry
            .metadata()
            .ok()
            .filter(|meta| meta.is_file())
            .is_some_and(|meta| {
                meta.modified()
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age >= spare)
            });
        if old_file && !keep(&file) {
            tracing::info!("a copy that no song stands for is removed");
            delete_own_copies(&copies, std::slice::from_ref(&file));
        }
    }
}

/// Looks through the app's own copies of music (the files directly in `copies`). One
/// the library does not know is taken into it: it may be the only copy the listener
/// has, and the library a new one in the place of a damaged one. What is of no use is
/// removed once it is older than `spare`: a file that turned out not to be music, a
/// copy left half written when the app was ended, one whose song was removed while the
/// file could not be. Nothing else would ever remove those, and the listener cannot
/// reach the folder.
fn look_through_copies(library: &Library, copies: &std::path::Path, spare: std::time::Duration) {
    // (By the folder's real name, as the library names the files in it.)
    let Ok(copies) = crate::library::resolved(copies) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&copies) else {
        return;
    };
    let files: Vec<std::path::PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| copies.join(entry.file_name()))
        .collect();
    let useless: std::collections::HashSet<std::path::PathBuf> =
        library.copies_of_no_use(&files).into_iter().collect();
    sweep_own_copies(&copies, |file| !useless.contains(file), spare);
}

/// What the system does to the sound (a phone: a call, headphones pulled out) is
/// answered the way a listener expects of a music player: paused while something else
/// has the sound, playing on afterwards only if it was this that stopped it and the
/// listener did not stop or pause it in the meantime, and silent when the output it
/// played to is gone. The player itself keeps track of that (it sees the listener's
/// commands in the order they came): see [`Command::InterruptionOver`].
fn observe_sound(player: &PlayerHandle) {
    use platform::SoundEvent;
    let player = player.clone();
    platform::sound::observe(move |event| match event {
        SoundEvent::Interrupted => player.send(Command::Interrupted),
        SoundEvent::InterruptionOver { resume } => {
            player.send(Command::InterruptionOver { resume });
        }
        SoundEvent::OutputGone => player.send(Command::Pause),
    });
}

/// On an iPhone the music folder is not chosen: it is the app's Documents folder, the
/// one place the user can put files into. It is made a music folder of the library
/// the first time the app starts.
///
/// On Android the phone's shared Music folder takes that place, but only as a first
/// choice: it is added once (`marker` says that it was), and the user may take it out
/// and add others.
fn add_phone_music_folder(library: &Library, marker: &std::path::Path) {
    let Some(folder) = AppPaths::phone_music_dir() else {
        tracing::warn!("the phone's music folder cannot be told: none is added");
        return;
    };
    // Noted once the folder is in the library: a start before the app may read the
    // phone's storage leaves it for the next one.
    let note = || {
        if !platform::COPIES_MUSIC_IN
            && let Err(error) = std::fs::write(marker, b"")
        {
            tracing::warn!("cannot note that the music folder was added: {error}");
        }
    };
    if !platform::COPIES_MUSIC_IN {
        if marker.exists() {
            return;
        }
    } else if let Err(error) = std::fs::create_dir_all(&folder) {
        tracing::warn!("cannot make the music folder: {error}");
        return;
    }
    if library.roots().iter().any(|root| root.path == folder) {
        note();
        return;
    }
    match library.add_folder(&folder) {
        Ok(_) => note(),
        Err(error) => tracing::warn!("cannot add the music folder: {error}"),
    }
}

/// Whether the app starts for the first time in its data folder: the library's
/// database is not there yet (asked before the library is opened, which makes it).
/// A database that cannot be looked for is not taken for one that is not there.
#[cfg(any(target_os = "ios", test))]
fn is_first_start(data_dir: &std::path::Path) -> bool {
    matches!(
        data_dir.join(crate::storage::db::DB_FILE_NAME).try_exists(),
        Ok(false)
    )
}

/// Library changes: repaint, and let the player drop tracks that no longer exist.
/// Only when tracks did leave the library: most notifications are progress (a scan,
/// loudness measuring) or edits, many a second during a long run, and each
/// `LibraryChanged` has the player look up every track in its queue.
fn tell_of_changes(core: &Arc<Core>) {
    let library = &core.library;
    let notify_core = core.clone();
    let seen_removals = std::sync::atomic::AtomicU64::new(library.removals());
    // The system's Now Playing display is told by the player, when what it plays changes:
    // a song that is only called something else now (its details were corrected, its file
    // read again) kept its old name there until the next one. (Compared with what the
    // display was told, whenever that was: a song that began does not notify the
    // library, and was not known here when it was corrected.)
    library.set_notifier(Box::new(move || {
        notify_core.request_repaint();
        let removals = notify_core.library.removals();
        // `fetch_max`: of notifications racing on two threads, only one sends.
        if seen_removals.fetch_max(removals, std::sync::atomic::Ordering::AcqRel) < removals {
            notify_core.player.send(Command::LibraryChanged);
        }
        let current = notify_core.player.snapshot().current;
        let song = current.and_then(|c| notify_core.library.snapshot().get(c.track_id).cloned());
        if notify_core.told_song.is_out_of_date(song.as_deref()) {
            notify_core.player.send(Command::CurrentSongChanged);
        }
    }));
}

/// Opens the library, starts the player and the file watcher.
pub fn start() -> Result<Startup, Box<dyn std::error::Error>> {
    let _ = PROCESS_START.set(std::time::Instant::now());
    let paths = AppPaths::resolve()?;
    logging::init(&paths.log_dir);
    tracing::info!(version = VERSION, "starting OnEum");
    // An iPhone keeps what an app left in its keychain when the app is removed: what
    // an earlier installation left there for the widgets is not this one's.
    #[cfg(target_os = "ios")]
    if is_first_start(&paths.data_dir) {
        platform::ios::widget::forget_earlier_installation();
    }
    let mut settings: Settings =
        crate::storage::settings::load_json::<Settings>(&paths.settings_file()).sanitized();
    // The room correction, where it is switched on (for any output device: see
    // `Settings::sounds`). One whose file cannot be read (gone, damaged) is not
    // applied, and must not be shown as if it were.
    let room = settings
        .any_sound_with_room()
        .then(|| crate::audio::room::Impulse::open(&paths.room_file()).map(Arc::new));
    let room_lost = matches!(room, Some(None));
    if room_lost {
        tracing::warn!("the room correction that was kept cannot be read: switched off");
        settings.room = None;
        settings.keep_sound();
    }
    let room = room.flatten();
    // A verification run keeps the passwords of network folders in memory: nothing
    // of such a run gets into the keychain of the person at the machine.
    if std::env::var_os("ONEUM_SCRIPT").is_some() {
        platform::secrets::use_memory();
    }
    crate::net::folders::set_known(&settings.network_folders);
    // Passwords of folders that are gone, which the system's store would not remove
    // when they went: tried again now.
    crate::net::folders::forget_passwords_left(&mut settings.passwords_to_forget);
    let system_prefers_korean = platform::locale::prefers_korean();
    let lang = settings.language.resolve(system_prefers_korean);

    let library_paths = LibraryPaths {
        data_dir: paths.data_dir.clone(),
        cache_dir: paths.cache_dir.clone(),
    };
    // An iPhone app's container (and the music in it) is given another path when the
    // app is updated or restored: the library follows it.
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|_| platform::CONTAINER_MOVES);
    // Folders that were linked (used where they are) on a phone, or by a Mac app in the
    // sandbox: the right to read
    // them has to be there before the library looks into them, and one that was moved
    // since is followed to its new place.
    let linked = platform::files::restore_linked_folders(&paths.data_dir);
    let moved: Vec<(std::path::PathBuf, std::path::PathBuf)> = linked
        .iter()
        .filter_map(|(was, now)| Some((was.clone(), now.clone()?)))
        .filter(|(was, now)| was != now)
        .collect();
    let (library, open_report) = Library::open_following(library_paths, home.as_deref(), &moved)?;

    // Albums that are pinned by a key that has just become another (see the report).
    if settings.follow_album_keys(&open_report.album_keys_changed)
        && let Err(error) =
            crate::storage::settings::save_json_atomic(&paths.settings_file(), &settings)
    {
        tracing::warn!("could not save the pins of albums whose keys changed: {error}");
    }

    if platform::PHONE {
        add_phone_music_folder(&library, &paths.data_dir.join("music-folder-added"));
    }
    // A linked folder that was moved and could not be followed is at least read at
    // its new place.
    for (_, now) in &moved {
        if !library.roots().iter().any(|root| root.path == *now)
            && let Err(error) = library.add_folder(now)
        {
            tracing::warn!("cannot add a linked folder at its new place: {error}");
        }
    }

    // The player host needs a way back to the core for change notifications; the core
    // needs the player handle. Tie the knot through a late-initialised slot.
    let core_slot: Arc<OnceLock<Arc<Core>>> = Arc::new(OnceLock::new());
    let slot = core_slot.clone();
    let host = Arc::new(host::LibraryHost::new(library.clone(), move || {
        if let Some(core) = slot.get() {
            core.request_repaint();
            refresh_now_playing(core);
        }
    }));
    let config = PlayerConfig {
        default_volume: 0.8,
        replaygain: settings.replaygain,
        eq: settings.eq,
        crossfeed: settings.crossfeed,
        crossfade_secs: settings
            .crossfade_secs
            .min(crate::app::settings::MAX_CROSSFADE_SECS),
        speed_percent: settings.speed_percent,
        correction: settings.active_correction().cloned(),
        room: room.clone().filter(|_| settings.sound().room),
        spatial: settings.spatial,
        radio: settings.radio,
        shuffle_by_album: settings.shuffle_by_album,
        shuffle_by_rating: settings.shuffle_by_rating,
        resume_long_tracks: settings.resume_long_tracks,
        device_pref: settings.output_device.clone(),
        output: settings.output,
        sounds: Some(Arc::new(settings.sounds(room.as_ref(), None))),
        ..PlayerConfig::default()
    };
    let (player, player_thread) = playback::player::spawn(host, config);
    let core = Arc::new(Core {
        library: library.clone(),
        player: player.clone(),
        paths,
        player_thread: Mutex::new(Some(player_thread)),
        repaint: OnceLock::new(),
        unsaved_settings: Mutex::new(None),
        told_song: ToldSong::default(),
    });
    let _ = core_slot.set(core.clone());

    tell_of_changes(&core);
    library.rescan();
    library.start_watching();
    // Where the app keeps copies of its own (Android): those of earlier runs that the
    // library does not know are taken in, or go if they are of no use. Not on this
    // thread: it reads files.
    if let Some(copies) = AppPaths::imported_copies_dir() {
        let library = library.clone();
        let swept = std::thread::Builder::new()
            .name("oneum-copies".into())
            .spawn(move || {
                look_through_copies(&library, &copies, std::time::Duration::from_secs(3600));
            });
        if let Err(error) = swept {
            tracing::warn!("no thread to look through the app's copies: {error}");
        }
    }

    keep_backups(&library, core.paths.settings_file());

    let wake_core = core.clone();
    app_hooks::set_waker(move || wake_core.request_repaint());
    observe_sound(&player);
    // A phone's app that has left the screen may be ended without another word: what
    // is not saved yet (where the song stands, the volume, a setting just changed) is
    // saved as it leaves. Music put into the app's folder while it was away is read
    // when it comes back.
    let (leaving_player, leaving_core) = (player.clone(), core.clone());
    let returning = library.clone();
    let marker = core.paths.data_dir.join("music-folder-added");
    platform::lifecycle::observe(
        move || {
            leaving_player.send(Command::SaveSession);
            leaving_core.save_unsaved_settings();
        },
        move || {
            // The phone's Music folder could not be read at the start (the right to
            // read music was given since): it is added now, not at the next start.
            if platform::PHONE {
                add_phone_music_folder(&returning, &marker);
            }
            returning.rescan();
        },
    );
    let sleep_player = player;
    platform::power::observe_sleep(move || sleep_player.send(Command::SystemWillSleep));
    // An iPhone may have started the app for a request of Siri, Shortcuts or a widget.
    #[cfg(target_os = "ios")]
    platform::ios::intents::app_started(&core);

    Ok(Startup {
        core,
        settings,
        room_lost,
        room,
        open_report,
        lang,
        system_prefers_korean,
    })
}

/// How long after the start the library is first looked at for a copy: not while the
/// start is still at work.
const FIRST_BACKUP_AFTER: std::time::Duration = std::time::Duration::from_secs(60);
/// How often it is looked at after that (whether it is time for one: `storage::backups`).
const BACKUP_LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Has the library copied about once a day for as long as the app runs (see
/// `library::restore`), on a thread of its own, which goes when the library does.
fn keep_backups(library: &Arc<Library>, settings_file: std::path::PathBuf) {
    let library = Arc::downgrade(library);
    let thread = std::thread::Builder::new()
        .name("oneum-backups".into())
        .spawn(move || {
            std::thread::sleep(FIRST_BACKUP_AFTER);
            while let Some(library) = library.upgrade() {
                back_up_library(&library, &settings_file);
                drop(library);
                std::thread::sleep(BACKUP_LOOK_EVERY);
            }
        });
    if let Err(error) = thread {
        tracing::warn!("no thread to copy the library: {error}");
    }
}

/// Copies the library if it is time for that.
fn back_up_library(library: &Library, settings_file: &std::path::Path) {
    let now = crate::library::unix_now();
    match library.back_up_if_due(now, || saved_searches(settings_file)) {
        Ok(Some(backup)) => {
            // (The database itself goes into the phone's backup.)
            if let Some(folder) = backup.path.parent() {
                platform::device_backup::leave_out(folder);
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!("the library could not be copied: {error}"),
    }
}

/// The saved searches in the settings file, as it is on the disk. Only looked at: a file
/// that cannot be read is for the start to deal with.
fn saved_searches(settings_file: &std::path::Path) -> Vec<crate::library::backup::Search> {
    #[derive(serde::Deserialize)]
    struct Held {
        #[serde(default)]
        smart_playlists: Vec<crate::app::settings::SmartPlaylist>,
    }
    let held: Option<Held> = std::fs::read(settings_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    held.map_or_else(Vec::new, |held| {
        (held.smart_playlists.into_iter())
            .map(|smart| crate::library::backup::Search {
                name: smart.name,
                query: smart.query,
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ToldSong, delete_own_copies, is_called_otherwise, is_first_start, look_through_copies,
        sweep_own_copies,
    };
    use crate::library::{Library, LibraryPaths};
    use crate::model::test_track;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// The system's display is told anew when the song that plays gets another title,
    /// artist, album or cover, and not for what it does not show (a play counted, a
    /// heart) or for another song (the player tells of that itself).
    #[test]
    fn a_song_that_is_called_something_else_is_told_to_the_system() {
        let before = test_track(1);
        let changed = |change: &dyn Fn(&mut crate::model::Track)| {
            let mut song = before.clone();
            change(&mut song);
            is_called_otherwise(Some(&before), Some(&song))
        };
        assert!(changed(&|song| song.title = "Another".into()));
        assert!(changed(&|song| song.artist = "Another".into()));
        assert!(changed(&|song| song.album = "Another".into()));
        assert!(changed(&|song| song.art_id = Some("cover".into())));
        assert!(!changed(&|song| song.favorite = !song.favorite));
        assert!(!changed(&|song| {
            song.id = 2;
            song.title = "Another".into();
        }));
        assert!(!is_called_otherwise(None, Some(&before)));
        assert!(!is_called_otherwise(Some(&before), None));
    }

    /// The song that plays is compared with what the display was told of it, and that is
    /// told as the song begins. (It was compared with the song that played when the
    /// library last changed: one that had begun since then, and was corrected while it
    /// played, kept its old title on the lock screen.)
    #[test]
    fn a_song_that_began_after_the_library_changed_is_told_when_it_is_corrected() {
        let (first, second) = (test_track(1), test_track(2));
        let told = ToldSong::default();
        assert!(!told.is_out_of_date(Some(&first)), "it was told nothing");
        told.tell(Some(Arc::new(first)));
        told.tell(Some(Arc::new(second.clone())));
        assert!(!told.is_out_of_date(Some(&second)));
        let mut corrected = second;
        corrected.title = "Another".into();
        assert!(told.is_out_of_date(Some(&corrected)));
        // Told of it, there is nothing more to tell.
        told.tell(Some(Arc::new(corrected.clone())));
        assert!(!told.is_out_of_date(Some(&corrected)));
        told.tell(None);
        assert!(!told.is_out_of_date(Some(&corrected)));
    }

    /// What an earlier installation left for an iPhone's widgets is taken away when
    /// the app starts for the first time in its data folder, and on no other start:
    /// from the moment the library has been opened there, what the widgets show is
    /// this installation's own.
    #[test]
    fn a_start_is_the_first_only_until_the_library_was_opened() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        // (The folders are made before the library is opened: `AppPaths::resolve`.)
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("settings.json"), b"{}").unwrap();
        assert!(is_first_start(&data_dir));

        let paths = crate::library::LibraryPaths {
            data_dir: data_dir.clone(),
            cache_dir: temp.path().join("cache"),
        };
        let (library, _) = crate::library::Library::open(paths).unwrap();
        library.shutdown();
        assert!(!is_first_start(&data_dir));

        // A database that cannot be looked for is not one that is not there.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = temp.path().join("locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let reads_all = std::fs::read_dir(&locked).is_ok();
            let first = is_first_start(&locked);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            if reads_all {
                eprintln!("note: skipped: this user reads folders it has no right to");
            } else {
                assert!(!first);
            }
        }
    }

    /// The sweep removes old files of the copies folder that no song stands for (a
    /// file that was no music, a half-written copy), and nothing else: not a copy a
    /// song stands for, not a new one (it may be on its way in), not a folder.
    #[test]
    fn the_sweep_removes_old_copies_no_song_stands_for() {
        use std::time::{Duration, SystemTime};
        let temp = tempfile::tempdir().unwrap();
        let copies = temp.path().join("Imported");
        std::fs::create_dir_all(copies.join("folder")).unwrap();
        let old = SystemTime::now() - Duration::from_secs(7200);
        let make = |name: &str, aged: bool| {
            let file = copies.join(name);
            std::fs::write(&file, b"x").unwrap();
            if aged {
                std::fs::File::options()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
            file
        };
        let song = make("song.flac", true);
        let no_music = make("notes.pls", true);
        let half = make("copy123.part", true);
        let fresh = make("just now.flac", false);
        let in_folder = copies.join("folder").join("deep.flac");
        std::fs::write(&in_folder, b"x").unwrap();

        let real = crate::library::resolved(&copies).unwrap();
        let in_library = |file: &std::path::Path| file == real.join("song.flac");
        sweep_own_copies(&copies, in_library, Duration::from_secs(3600));
        assert!(song.exists(), "a song stands for it");
        assert!(!no_music.exists() && !half.exists(), "old and unused: gone");
        assert!(fresh.exists(), "a new one is left alone");
        assert!(in_folder.exists() && copies.join("folder").is_dir());
        // A folder that is not there: nothing happens.
        sweep_own_copies(&temp.path().join("none"), |_| false, Duration::ZERO);
    }

    /// An hour: a copy that is newer is not looked at for removal.
    const SPARE: std::time::Duration = std::time::Duration::from_secs(3600);

    /// Makes `file` two hours old.
    fn age(file: &Path) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * SPARE)
            .unwrap();
    }

    /// Minimal 16-bit mono PCM WAV, a quarter of a second long, two hours old.
    fn write_wav(path: &Path) {
        let data = vec![0u8; 4000];
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        std::fs::write(path, bytes).unwrap();
        age(path);
    }

    /// A library in `dir` whose songs are the app's own copies in `dir/Imported`:
    /// the library, that folder, and the copies.
    fn with_copies(dir: &Path) -> (LibraryPaths, PathBuf, [PathBuf; 2]) {
        let copies = dir.join("Imported");
        std::fs::create_dir_all(&copies).unwrap();
        let copies = crate::library::resolved(&copies).unwrap();
        let songs = [copies.join("one.wav"), copies.join("two.wav")];
        for song in &songs {
            write_wav(song);
        }
        let paths = LibraryPaths {
            data_dir: dir.join("data"),
            cache_dir: dir.join("cache"),
        };
        let library = Library::open(paths.clone()).unwrap().0;
        assert_eq!(library.import_files(&songs).len(), 2);
        library.shutdown();
        (paths, copies, songs)
    }

    fn songs_of(library: &Arc<Library>) -> Vec<PathBuf> {
        let snapshot = library.snapshot();
        let mut paths: Vec<PathBuf> = snapshot.tracks.iter().map(|t| t.path.clone()).collect();
        paths.sort();
        paths
    }

    /// The library's database was damaged and a new, empty one took its place: the
    /// app's own copies of music (the only ones there may be) are not swept away as
    /// files no song stands for, but are songs of the new library. Also when the app
    /// was ended before it came to that, and the next start finds a library that is
    /// empty and not damaged. (Every copy older than an hour was deleted.)
    #[test]
    fn copies_are_taken_into_the_library_that_takes_the_place_of_a_damaged_one() {
        for ended_before in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (paths, copies, songs) = with_copies(temp.path());
            let half = copies.join("copy123.part");
            let no_music = copies.join("no music.wav");
            for file in [&half, &no_music] {
                std::fs::write(file, b"nothing that plays").unwrap();
                age(file);
            }
            for file in std::fs::read_dir(&paths.data_dir).unwrap() {
                std::fs::write(file.unwrap().path(), vec![0x5a_u8; 8192]).unwrap();
            }
            let (mut library, report) = Library::open(paths.clone()).unwrap();
            assert!(report.recovered_corrupt_db.is_some());
            assert!(library.snapshot().is_empty());
            if ended_before {
                library.shutdown();
                drop(library);
                let (again, report) = Library::open(paths.clone()).unwrap();
                assert!(report.recovered_corrupt_db.is_none());
                library = again;
            }
            // This start and the next.
            for _ in 0..2 {
                look_through_copies(&library, &copies, SPARE);
                assert!(songs.iter().all(|song| song.exists()), "the copies stay");
                assert_eq!(songs_of(&library), songs, "and are songs");
                assert!(!half.exists() && !no_music.exists(), "what is none goes");
                library.shutdown();
                library = Library::open(paths.clone()).unwrap().0;
            }
            library.shutdown();
        }
    }

    /// The copy of the day holds the saved searches, which the settings file keeps. (A
    /// settings file that is not there or cannot be read keeps no copy from being made.)
    #[test]
    fn the_copy_of_the_day_holds_the_saved_searches() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _, _) = with_copies(temp.path());
        let library = Library::open(paths).unwrap().0;
        let file = temp.path().join("settings.json");
        assert!(super::saved_searches(&file).is_empty());
        std::fs::write(&file, b"{ half").unwrap();
        assert!(super::saved_searches(&file).is_empty());
        let settings = crate::app::settings::Settings {
            smart_playlists: vec![crate::app::settings::SmartPlaylist {
                name: "Loved".into(),
                query: "fav:yes".into(),
            }],
            ..Default::default()
        };
        crate::storage::settings::save_json_atomic(&file, &settings).unwrap();
        super::back_up_library(&library, &file);
        super::back_up_library(&library, &file);
        let backups = library.backups();
        assert_eq!(backups.len(), 1);
        let brought = library.bring_back(&backups[0]).unwrap();
        assert_eq!(brought.searches.len(), 1);
        assert_eq!(brought.searches[0].name, "Loved");
        library.shutdown();
    }

    /// While the database does not take the copies in (a full disk), none is removed,
    /// however often the app is started: they are taken in once it can.
    #[test]
    fn copies_the_library_cannot_take_in_yet_stay() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, copies, songs) = with_copies(temp.path());
        let db = rusqlite::Connection::open(paths.data_dir.join("library.db")).unwrap();
        // (An empty library that refuses songs: a trigger stands in for a full disk.)
        db.execute_batch(
            "DELETE FROM tracks; \
             CREATE TRIGGER full BEFORE INSERT ON tracks \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        for _ in 0..2 {
            let library = Library::open(paths.clone()).unwrap().0;
            look_through_copies(&library, &copies, SPARE);
            assert!(songs.iter().all(|song| song.exists()), "the copies stay");
            assert!(library.snapshot().is_empty());
            library.shutdown();
        }
        db.execute_batch("DROP TRIGGER full").unwrap();
        let library = Library::open(paths).unwrap().0;
        look_through_copies(&library, &copies, SPARE);
        assert_eq!(songs_of(&library), songs);
        library.shutdown();
    }

    /// A song the listener removed does not come back because its copy could not be
    /// deleted then: the copy goes with the next start.
    #[test]
    fn a_copy_of_a_removed_song_goes_and_does_not_come_back() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, copies, songs) = with_copies(temp.path());
        let library = Library::open(paths).unwrap().0;
        let removed = library.import_files(&songs[..1]);
        library.remove_tracks(&removed).unwrap();
        look_through_copies(&library, &copies, SPARE);
        assert!(!songs[0].exists() && songs[1].exists());
        assert_eq!(songs_of(&library), songs[1..]);
        library.shutdown();
    }

    /// Only the app's own copies are deleted: files directly in the folder it keeps
    /// them in. A file elsewhere (the listener's music), one deeper inside that
    /// folder, and the folder itself are left alone.
    #[test]
    fn only_the_apps_own_copies_are_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let copies = temp.path().join("Imported");
        let music = temp.path().join("Music");
        std::fs::create_dir_all(copies.join("deeper")).unwrap();
        std::fs::create_dir_all(&music).unwrap();
        let copy = copies.join("song.flac");
        let other_copy = copies.join("song (2).flac");
        let deeper = copies.join("deeper").join("song.flac");
        let theirs = music.join("song.flac");
        for file in [&copy, &other_copy, &deeper, &theirs] {
            std::fs::write(file, b"music").unwrap();
        }
        delete_own_copies(
            &copies,
            &[
                copy.clone(),
                deeper.clone(),
                theirs.clone(),
                copies.clone(),
                copies.join("not-there.flac"),
                copies.join("..").join("Music").join("song.flac"),
            ],
        );
        assert!(!copy.exists(), "the copy of the removed song is gone");
        assert!(other_copy.exists(), "a copy that was not named stays");
        assert!(deeper.exists() && theirs.exists() && copies.is_dir());

        // The folder is named through a link (as an Android app's folder is), the
        // file by the folder's real name: it is the same folder.
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&copies, &link).unwrap();
            delete_own_copies(&link, std::slice::from_ref(&other_copy));
            assert!(!other_copy.exists(), "found through the link");
        }
        // A folder that is not there: nothing is deleted, nothing fails.
        delete_own_copies(&temp.path().join("none"), std::slice::from_ref(&theirs));
        assert!(theirs.exists());
    }
}
