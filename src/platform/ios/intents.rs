//! What the system asks of the app without its screen: the buttons of the home screen
//! widgets (from iOS 17), Siri and the Shortcuts app.
//!
//! The system finds these actions ("intents") by their Swift types, so they are
//! written in Swift (ios/Intents, compiled by build.rs). Each of them hands its
//! request over here in words ("play", "play_playlist 12"), and `app::intents` carries
//! it out and says what came of it. The system starts the app for a request where it
//! is not running; it may do so without giving it a window, and then none of what the
//! window's coming brings is there. So a request waits until the library is open and
//! the player has its queue, and what else is needed to play without a window is seen
//! to here.
use super::{lifecycle, run_on_main, widget};
use crate::app::intents::{self, Patience, Refusal, Request};
use crate::app::{self, Core, panics};
use objc2::MainThreadMarker;
use objc2_ui_kit::{UIApplication, UIApplicationState};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Until the app has opened its library, and then again until its player is ready. The
/// system gives a request about half a minute in all.
const READY: Duration = Duration::from_secs(8);
/// Until what was asked for has happened: a song may be read over the network.
const DONE: Duration = Duration::from_secs(10);

/// Takes the answer: what was asked with, 0 or the number of a [`Refusal`], and what
/// was asked for in words (the playlists).
type Answer = extern "C" fn(*mut c_void, i32, *const c_char);
type Ask = extern "C" fn(*const c_char, *mut c_void, Option<Answer>);

#[cfg(oneum_widget_bridge)]
unsafe extern "C" {
    /// ios/Intents/PlayerIntents.swift.
    fn oneum_intents_install(ask: Ask);
    /// ios/Intents/AppShortcuts.swift.
    fn oneum_intents_playlists_changed();
}

/// The app, once it has started.
static CORE: Mutex<Option<Arc<Core>>> = Mutex::new(None);
static STARTED: Condvar = Condvar::new();
/// Requests are carried out one at a time: each is answered from what the player does.
static ONE_BY_ONE: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets the Swift side reach the app. Before the app's run loop starts: the first
/// request may be the reason the app was started.
pub fn install() {
    let ask: Ask = ask;
    // SAFETY: the function is there for the whole life of the program, and does what
    // the Swift side expects of it (see `ask`).
    #[cfg(oneum_widget_bridge)]
    unsafe {
        oneum_intents_install(ask)
    };
    #[cfg(not(oneum_widget_bridge))]
    let _ = ask;
    #[cfg(any(debug_assertions, feature = "automation"))]
    testing::at_start();
}

/// The library is open and the player made: requests can be carried out.
pub fn app_started(core: &Arc<Core>) {
    *lock(&CORE) = Some(core.clone());
    STARTED.notify_all();
    playlists_may_have_changed();
}

/// Siri knows the names of the playlists that were there when it was last told: it is
/// told at the start and when the app leaves the screen (they are changed on it).
pub(super) fn playlists_may_have_changed() {
    static TOLD: Mutex<Option<String>> = Mutex::new(None);
    let Some(core) = lock(&CORE).clone() else {
        return;
    };
    let now = intents::playlists(&core.library);
    let mut told = lock(&TOLD);
    if told.as_ref() == Some(&now) {
        return;
    }
    *told = Some(now);
    // SAFETY: a function without arguments, from any thread.
    #[cfg(oneum_widget_bridge)]
    unsafe {
        oneum_intents_playlists_changed()
    };
}

/// Where an answer goes. One is given whatever happens: the system waits for it.
struct Reply {
    context: *mut c_void,
    answer: Option<Answer>,
}

// SAFETY: the context is a box of the Swift side's that may be opened on any thread; it
// is only passed on, once.
unsafe impl Send for Reply {}

impl Reply {
    fn give(mut self, outcome: Result<String, Refusal>) {
        self.send(outcome);
    }

    fn send(&mut self, outcome: Result<String, Refusal>) {
        let Some(answer) = self.answer.take() else {
            return;
        };
        let (code, text) = match outcome {
            Ok(text) => (0, text),
            Err(refusal) => (refusal as i32, String::new()),
        };
        // (JSON has no zero byte in it.)
        let text = CString::new(text).unwrap_or_default();
        answer(self.context, code, text.as_ptr());
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.send(Err(Refusal::NotReady));
    }
}

/// Called by the Swift side, on a thread of its own choosing, with the request in words.
/// Returns at once; `answer` is called once, on another thread.
extern "C" fn ask(words: *const c_char, context: *mut c_void, answer: Option<Answer>) {
    let reply = Reply { context, answer };
    if words.is_null() {
        return;
    }
    // SAFETY: a C string that is there for the duration of the call.
    let words = unsafe { CStr::from_ptr(words) }
        .to_string_lossy()
        .into_owned();
    let spawned = std::thread::Builder::new()
        .name("intents".into())
        .spawn(move || {
            // (A panic here is no reason to leave the system without an answer.)
            let outcome = panics::catch(|| handle(&words)).unwrap_or(Err(Refusal::NotReady));
            match &outcome {
                Ok(_) => tracing::info!("asked by the system: {words}"),
                Err(refusal) => tracing::info!("asked by the system: {words}: {refusal:?}"),
            }
            reply.give(outcome);
        });
    if let Err(error) = spawned {
        tracing::warn!("a request of the system is not carried out: {error}");
    }
}

fn handle(words: &str) -> Result<String, Refusal> {
    let core = started().ok_or(Refusal::NotReady)?;
    if words == "playlists" {
        return Ok(intents::playlists(&core.library));
    }
    let request = Request::parse(words).ok_or(Refusal::NotReady)?;
    let _one = lock(&ONE_BY_ONE);
    if !intents::has_window(&core) {
        do_without_window(&core);
    }
    let patience = Patience {
        ready: READY,
        done: DONE,
    };
    let outcome = intents::carry_out(&core, request, patience);
    // Before the answer: a widget whose button was touched is drawn again right after
    // it, with what lies there then.
    widget::update_and_wait(intents::song_now(&core).as_ref());
    outcome.map(|()| String::new())
}

/// The app, waited for if it is still starting.
fn started() -> Option<Arc<Core>> {
    let (core, _) = STARTED
        .wait_timeout_while(lock(&CORE), READY, |core| core.is_none())
        .unwrap_or_else(PoisonError::into_inner);
    core.clone()
}

/// The app was started without its window, which otherwise brings the controls of the
/// lock screen and learns from the scene whether the app is on screen.
fn do_without_window(core: &Arc<Core>) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let core = core.clone();
    run_on_main(move || {
        // (It may have come meanwhile, and brought them.)
        if intents::has_window(&core) {
            return;
        }
        if let Some(main) = MainThreadMarker::new()
            && UIApplication::sharedApplication(main).applicationState()
                == UIApplicationState::Background
        {
            lifecycle::started_in_background();
        }
        app::install_media_session(&core);
    });
}

/// For the verification channel (src/ui/automation.rs): intents carried out as the
/// system does it once it has started the app, by making them and calling their
/// `perform()` (ios/Bridge/IntentsCheck.swift).
#[cfg(any(debug_assertions, feature = "automation"))]
pub mod testing {
    use super::{Answer, CStr, CString, Mutex, c_char, c_void, lock};

    #[cfg(oneum_widget_bridge)]
    unsafe extern "C" {
        fn oneum_intents_perform(words: *const c_char, context: *mut c_void, answer: Answer);
    }

    /// What was asked for, and what the intent said ("done", or why not in the words
    /// the listener is told), in the order the answers came.
    static ANSWERS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

    /// `ONEUM_INTENT`: carried out as the program starts, when there is no library, no
    /// player and no window yet. (Not listened to without the verification script.)
    pub(super) fn at_start() {
        if std::env::var_os("ONEUM_SCRIPT").is_some()
            && let Ok(words) = std::env::var("ONEUM_INTENT")
        {
            perform(&words);
        }
    }

    extern "C" fn answered(context: *mut c_void, _code: i32, said: *const c_char) {
        // SAFETY: the string that `perform` gave away, once.
        let words = unsafe { CString::from_raw(context.cast()) };
        // SAFETY: a C string that is there for the duration of the call.
        let said = unsafe { CStr::from_ptr(said) };
        lock(&ANSWERS).push((
            words.to_string_lossy().into_owned(),
            said.to_string_lossy().into_owned(),
        ));
    }

    /// Carries the intent out that `words` names; the answer is in [`answers`] later.
    pub fn perform(words: &str) {
        let Ok(words) = CString::new(words) else {
            return;
        };
        let context = words.clone().into_raw().cast::<c_void>();
        // SAFETY: the words are there for the duration of the call; `answered` is
        // called once and takes the context back.
        #[cfg(oneum_widget_bridge)]
        unsafe {
            oneum_intents_perform(words.as_ptr(), context, answered)
        };
        #[cfg(not(oneum_widget_bridge))]
        answered(context, 0, c"no intents in this build".as_ptr());
    }

    pub fn answers() -> Vec<(String, String)> {
        lock(&ANSWERS).clone()
    }
}
