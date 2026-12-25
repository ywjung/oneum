//! The whole app without a window, a sound device or the system's services: for the tests
//! that drive it as a listener would (see `ui::monkey`). The library, the player, the
//! host between them and the settings are the real ones; the sound goes to a thread that
//! takes it as a device would and throws it away.
use super::paths::AppPaths;
use super::settings::Settings;
use super::{Core, Startup, ToldSong, host, tell_of_changes};
use crate::audio::Engine;
use crate::i18n::Lang;
use crate::library::{Library, LibraryPaths};
use crate::playback::{self, PlayerConfig};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Stands in for the sound device for as long as it lives.
pub(crate) struct Device {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Starts the app in the data folder `root`, as `super::start` does in the user's.
pub(crate) fn start(root: &Path, lang: Lang) -> (Startup, Device) {
    let paths = AppPaths {
        data_dir: root.join("data"),
        cache_dir: root.join("cache"),
        log_dir: root.join("logs"),
    };
    for dir in [&paths.data_dir, &paths.cache_dir, &paths.log_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // Nothing of a test gets into the keychain of whoever runs it.
    crate::platform::secrets::use_memory();
    let mut settings: Settings =
        crate::storage::settings::load_json::<Settings>(&paths.settings_file()).sanitized();
    let room = settings
        .any_sound_with_room()
        .then(|| crate::audio::room::Impulse::open(&paths.room_file()).map(Arc::new))
        .flatten();
    crate::net::folders::set_known(&settings.network_folders);
    let (library, open_report) = Library::open(LibraryPaths {
        data_dir: paths.data_dir.clone(),
        cache_dir: paths.cache_dir.clone(),
    })
    .unwrap();
    settings.follow_album_keys(&open_report.album_keys_changed);

    let core_slot: Arc<OnceLock<Arc<Core>>> = Arc::new(OnceLock::new());
    let slot = core_slot.clone();
    let host = Arc::new(host::LibraryHost::new(library.clone(), move || {
        if let Some(core) = slot.get() {
            core.request_repaint();
        }
    }));
    let config = PlayerConfig {
        default_volume: 0.8,
        replaygain: settings.replaygain,
        eq: settings.eq,
        crossfeed: settings.crossfeed,
        crossfade_secs: settings.crossfade_secs,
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
    let gain = settings.replaygain;
    let (give, take) = std::sync::mpsc::channel();
    let (player, player_thread) =
        playback::player::spawn_with_engine(host, config, move |volume| {
            let (engine, renderer) = Engine::new_offline(44_100, volume, gain);
            give.send(renderer).unwrap();
            engine
        });
    let mut renderer = take.recv().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let device = Device {
        stop,
        thread: Some(std::thread::spawn(move || {
            let mut out = vec![0.0f32; 1024];
            while !stopped.load(Ordering::Relaxed) {
                renderer.render(&mut out, 2);
                assert!(
                    out.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
                    "not a sample a device takes"
                );
                // About three times as fast as it would be heard.
                std::thread::sleep(Duration::from_millis(4));
            }
        })),
    };
    let core = Arc::new(Core {
        library,
        player,
        paths,
        player_thread: Mutex::new(Some(player_thread)),
        repaint: OnceLock::new(),
        unsaved_settings: Mutex::new(None),
        told_song: ToldSong::default(),
    });
    let _ = core_slot.set(core.clone());
    tell_of_changes(&core);
    core.library.rescan();
    let startup = Startup {
        core,
        settings,
        room_lost: false,
        room,
        open_report,
        lang,
        system_prefers_korean: lang == Lang::Ko,
    };
    (startup, device)
}
