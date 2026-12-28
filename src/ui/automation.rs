//! Scripted UI driving for verification (inactive unless `ONEUM_SCRIPT` is set).
//!
//! The app reads commands appended to the script file and feeds them into egui as real
//! input events (pointer, keys, text), so hit-testing, focus and shortcuts are exercised
//! exactly as with a mouse and keyboard. `shot` and `dump` report what happened.
//!
//! Commands (one per line, coordinates in points):
//!   click X Y [cmd] [shift] · dclick X Y · rclick X Y · move X Y · drag X1 Y1 X2 Y2
//!   scroll X Y DY · key NAME [cmd] [shift] [alt] · text STRING · wait MS
//!   tap X Y · hold X Y [MS] · swipe X1 Y1 X2 Y2 [STEPS] (a finger on a touch screen:
//!   touch events with the pointer events a touch screen sends along; a swipe moves
//!   one step a frame, so it carries the speed that lets a list coast on)
//!   finger down|move|up|cancel X Y (the parts of a gesture one by one, to look at the
//!   screen while a finger is still on it; `cancel` is the system taking the touch away)
//!   shot FILE.png · dump FILE.json · open PATH · volume V · quit
//!   oskey KEYCODE [cmd] [shift] [alt] (real OS key event; the app has to be the active one)
//!   menukey KEYCODE [cmd] [shift] [alt] (the same key handed to the menu bar; works in the background)
//!   · inputsource ID · activate · hide
//!   front / back (keep the window above others without taking focus, and undo) · resize W H · menu ID (a menu-bar command: song_play_next, toggle_mute, …;
//!   play_pause, next and previous also on a phone)
//!   (`menu` also takes loudness_start / loudness_stop / loudness_forget: the buttons of the
//!   analysis card in Settings)
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, pos2};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Steps the app itself has to carry out.
pub(super) enum AppStep {
    Shot(PathBuf),
    Dump(PathBuf),
    Open(PathBuf),
    Volume(f32),
    Quit,
    OsKey(u16, bool, bool, bool),
    /// A key press handed straight to the menu bar's key equivalents.
    MenuKey(u16, bool, bool, bool),
    InputSource(String),
    Activate,
    Hide,
    Resize(f32, f32),
    /// A menu-bar command by its id (stands in for choosing the menu item).
    Menu(String),
    /// Keep the window in front without taking keyboard focus, until `Back`.
    Front,
    Back,
    /// Makes the phone's meters fail once when they are next drawn ("fail meters"): the
    /// app is to survive that and say what happened.
    FailMeters,
    /// `restore removed`: what "Bring Back Removed Songs" of the library settings does.
    RestoreRemoved,
    /// `copy report`: what the "Copy the Record" button of the About page does.
    CopyReport,
    /// `intent <words>`: what Siri, Shortcuts or a widget's button asks of the iPhone
    /// app (ios/Bridge/IntentsCheck.swift says which words); the answers are in the dump.
    Intent(String),
    /// `fail device`: takes the graphics device away, as a driver does that loses it.
    /// `fail device untold` does so without the app being told, which is how the app
    /// ended on a phone before it looked out for this.
    LoseDevice {
        told: bool,
    },
    /// The network view, by words instead of clicks ("add <address>", "open <n>", "up",
    /// "reload", "saved <n>", "forget <n>").
    Network(String),
    /// `a11y on <words>` / `a11y tap <words>`: asks of the accessibility node that says
    /// the words what TalkBack would: to move onto it, or a double tap (Android).
    Accessibility {
        tap: bool,
        said: String,
    },
}

enum Step {
    Input(Vec<Event>, Modifiers),
    /// Like `Input`, but consecutive gesture steps are timestamped 20 ms apart no matter
    /// how slowly frames arrive (the OS throttles frames of background windows, which
    /// would otherwise turn a double-click into two single clicks).
    Gesture(Vec<Event>, Modifiers),
    Wait(u64),
    App(AppStep),
}

pub(super) struct Automation {
    path: PathBuf,
    offset: u64,
    partial: String,
    steps: VecDeque<Step>,
    wait_until: Option<Instant>,
    gesture_time: Option<f64>,
    pub(super) app_steps: Vec<AppStep>,
}

fn mods(words: &[&str]) -> Modifiers {
    let mut m = Modifiers::default();
    for w in words {
        match *w {
            "cmd" => {
                m.command = true;
                m.mac_cmd = true;
            }
            "ctrl" => m.ctrl = true,
            "shift" => m.shift = true,
            "alt" => m.alt = true,
            _ => {}
        }
    }
    m
}

fn button(pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) -> Event {
    Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers,
    }
}

/// What a touch screen sends for one finger at `pos`: the touch itself and the pointer
/// event that stands for it (as `egui-winit` does for a real touch).
fn touch(pos: Pos2, phase: egui::TouchPhase) -> Vec<Event> {
    let none = Modifiers::default();
    let finger = Event::Touch {
        device_id: egui::TouchDeviceId(1),
        id: egui::TouchId(1),
        phase,
        pos,
        force: None,
    };
    match phase {
        egui::TouchPhase::Start => vec![
            finger,
            Event::PointerMoved(pos),
            button(pos, PointerButton::Primary, true, none),
        ],
        egui::TouchPhase::Move => vec![finger, Event::PointerMoved(pos)],
        egui::TouchPhase::End => vec![
            finger,
            button(pos, PointerButton::Primary, false, none),
            Event::PointerGone,
        ],
        egui::TouchPhase::Cancel => vec![finger, Event::PointerGone],
    }
}

/// Whether the window whose input this is shows what a pass draws (not hidden, not
/// covered whole).
pub(super) fn shows_something(raw: &egui::RawInput) -> bool {
    raw.viewports
        .get(&raw.viewport_id)
        .and_then(egui::ViewportInfo::visible)
        .unwrap_or(true)
}

/// What a mouse, a trackpad or a finger sends. The script's own events of these kinds
/// are added after the real ones have been looked at.
fn of_a_real_pointer(event: &Event) -> bool {
    matches!(
        event,
        Event::PointerMoved(_)
            | Event::MouseMoved(_)
            | Event::PointerButton { .. }
            | Event::PointerGone
            | Event::MouseWheel { .. }
            | Event::Touch { .. }
    )
}

/// The verification channel exists only in builds made for verification: debug builds
/// and release builds with the `automation` feature (what `scripts/dev/run.sh` builds).
/// A script can do everything the user can and write files where it likes, so the app
/// that is given to users must not listen for one, whatever its environment says.
pub(super) const AVAILABLE: bool = cfg!(any(debug_assertions, feature = "automation"));

/// A name that is in the program only where the channel is: what checks an app before
/// it is given out looks for it there (`scripts/ios-archive.sh`).
#[cfg(any(debug_assertions, feature = "automation"))]
#[used]
static MARK: [u8; 26] = *b"oneum-verification-channel";

impl Automation {
    pub(super) fn from_env() -> Option<Self> {
        if !AVAILABLE {
            return None;
        }
        let path = PathBuf::from(std::env::var_os("ONEUM_SCRIPT")?);
        Some(Self {
            path,
            offset: 0,
            partial: String::new(),
            steps: VecDeque::new(),
            wait_until: None,
            gesture_time: None,
            app_steps: Vec::new(),
        })
    }

    /// How soon the next frame is needed to keep the script moving.
    pub(super) fn poll_interval(&self) -> Duration {
        Duration::from_millis(if self.steps.is_empty() && self.wait_until.is_none() {
            100
        } else {
            16
        })
    }

    fn read_new_lines(&mut self) {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut text = String::new();
        if let Ok(n) = file.read_to_string(&mut text) {
            self.offset += n as u64;
        }
        self.partial.push_str(&text);
        while let Some(end) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=end).collect();
            self.parse(line.trim());
        }
    }

    fn parse(&mut self, line: &str) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let num = |i: usize| words.get(i).and_then(|w| w.parse::<f32>().ok());
        let point = |i: usize| Some(pos2(num(i)?, num(i + 1)?));
        let rest = |n: usize| {
            line.splitn(n + 1, char::is_whitespace)
                .nth(n)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let none = Modifiers::default();
        match words.first().copied() {
            Some("click" | "dclick" | "rclick") => {
                let Some(p) = point(1) else { return };
                let m = mods(&words[3..]);
                let which = if words[0] == "rclick" {
                    PointerButton::Secondary
                } else {
                    PointerButton::Primary
                };
                self.steps
                    .push_back(Step::Input(vec![Event::PointerMoved(p)], m));
                let times = if words[0] == "dclick" { 2 } else { 1 };
                for _ in 0..times {
                    self.steps
                        .push_back(Step::Gesture(vec![button(p, which, true, m)], m));
                    self.steps
                        .push_back(Step::Gesture(vec![button(p, which, false, m)], m));
                }
            }
            Some("move") => {
                if let Some(p) = point(1) {
                    self.steps
                        .push_back(Step::Input(vec![Event::PointerMoved(p)], none));
                }
            }
            Some("drag") => {
                let (Some(a), Some(b)) = (point(1), point(3)) else {
                    return;
                };
                self.steps
                    .push_back(Step::Input(vec![Event::PointerMoved(a)], none));
                self.steps.push_back(Step::Input(
                    vec![button(a, PointerButton::Primary, true, none)],
                    none,
                ));
                for i in 1..=8 {
                    let t = i as f32 / 8.0;
                    self.steps.push_back(Step::Input(
                        vec![Event::PointerMoved(a + (b - a) * t)],
                        none,
                    ));
                }
                self.steps.push_back(Step::Input(
                    vec![button(b, PointerButton::Primary, false, none)],
                    none,
                ));
            }
            Some("tap" | "hold") => {
                let Some(p) = point(1) else { return };
                self.steps
                    .push_back(Step::Input(touch(p, egui::TouchPhase::Start), none));
                if words[0] == "hold" {
                    // Long enough for a long press unless told otherwise.
                    self.steps
                        .push_back(Step::Wait(num(3).map_or(1000, |ms| ms.max(0.0) as u64)));
                }
                self.steps
                    .push_back(Step::Gesture(touch(p, egui::TouchPhase::End), none));
            }
            Some("finger") => {
                let (Some(phase), Some(p)) = (words.get(1), point(2)) else {
                    return;
                };
                let phase = match *phase {
                    "down" => egui::TouchPhase::Start,
                    "move" => egui::TouchPhase::Move,
                    "up" => egui::TouchPhase::End,
                    // Taken away by the system (the swipe to another app, a call).
                    "cancel" => egui::TouchPhase::Cancel,
                    _ => return,
                };
                self.steps.push_back(Step::Input(touch(p, phase), none));
            }
            Some("swipe") => {
                let (Some(a), Some(b)) = (point(1), point(3)) else {
                    return;
                };
                let count = num(5).map_or(12, |n| (n as usize).clamp(1, 240));
                self.steps
                    .push_back(Step::Input(touch(a, egui::TouchPhase::Start), none));
                for i in 1..=count {
                    let t = i as f32 / count as f32;
                    self.steps.push_back(Step::Input(
                        touch(a + (b - a) * t, egui::TouchPhase::Move),
                        none,
                    ));
                }
                self.steps
                    .push_back(Step::Input(touch(b, egui::TouchPhase::End), none));
            }
            Some("scroll") => {
                let (Some(p), Some(dy)) = (point(1), num(3)) else {
                    return;
                };
                self.steps
                    .push_back(Step::Input(vec![Event::PointerMoved(p)], none));
                self.steps.push_back(Step::Input(
                    vec![Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, dy),
                        phase: egui::TouchPhase::Move,
                        modifiers: none,
                        source: egui::MouseWheelSource::Wheel,
                    }],
                    none,
                ));
            }
            Some("key") => {
                let Some(key) = words.get(1).and_then(|n| Key::from_name(n)) else {
                    return;
                };
                let m = mods(&words[2..]);
                let event = |pressed| Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: m,
                };
                self.steps.push_back(Step::Input(vec![event(true)], m));
                self.steps.push_back(Step::Input(vec![event(false)], m));
            }
            Some("text") => self
                .steps
                .push_back(Step::Input(vec![Event::Text(rest(1))], none)),
            Some("wait") => self
                .steps
                .push_back(Step::Wait(num(1).unwrap_or(100.0) as u64)),
            Some("shot") => self
                .steps
                .push_back(Step::App(AppStep::Shot(PathBuf::from(rest(1))))),
            Some("dump") => self
                .steps
                .push_back(Step::App(AppStep::Dump(PathBuf::from(rest(1))))),
            Some("open") => self
                .steps
                .push_back(Step::App(AppStep::Open(PathBuf::from(rest(1))))),
            Some("volume") => self
                .steps
                .push_back(Step::App(AppStep::Volume(num(1).unwrap_or(0.0)))),
            Some("quit") => self.steps.push_back(Step::App(AppStep::Quit)),
            Some("restore") if words.get(1) == Some(&"removed") => {
                self.steps.push_back(Step::App(AppStep::RestoreRemoved));
            }
            Some("intent") => self.steps.push_back(Step::App(AppStep::Intent(rest(1)))),
            Some("copy") if words.get(1) == Some(&"report") => {
                self.steps.push_back(Step::App(AppStep::CopyReport));
            }
            Some("fail") if words.get(1) == Some(&"meters") => {
                self.steps.push_back(Step::App(AppStep::FailMeters));
            }
            Some("fail") if words.get(1) == Some(&"device") => {
                let told = words.get(2) != Some(&"untold");
                self.steps
                    .push_back(Step::App(AppStep::LoseDevice { told }));
            }
            Some("net") => self.steps.push_back(Step::App(AppStep::Network(rest(1)))),
            Some("a11y") => {
                let tap = words.get(1) == Some(&"tap");
                self.steps
                    .push_back(Step::App(AppStep::Accessibility { tap, said: rest(2) }));
            }
            Some("oskey") => {
                let Some(code) = words.get(1).and_then(|w| w.parse::<u16>().ok()) else {
                    return;
                };
                let (cmd, shift) = (words.contains(&"cmd"), words.contains(&"shift"));
                let alt = words.contains(&"alt");
                self.steps
                    .push_back(Step::App(AppStep::OsKey(code, cmd, shift, alt)));
            }
            Some("menukey") => {
                let Some(code) = words.get(1).and_then(|w| w.parse::<u16>().ok()) else {
                    return;
                };
                self.steps.push_back(Step::App(AppStep::MenuKey(
                    code,
                    words.contains(&"cmd"),
                    words.contains(&"shift"),
                    words.contains(&"alt"),
                )));
            }
            Some("inputsource") => self
                .steps
                .push_back(Step::App(AppStep::InputSource(rest(1)))),
            Some("resize") => {
                if let (Some(w), Some(h)) = (num(1), num(2)) {
                    self.steps.push_back(Step::App(AppStep::Resize(w, h)));
                }
            }
            Some("menu") => self.steps.push_back(Step::App(AppStep::Menu(rest(1)))),
            Some("activate") => self.steps.push_back(Step::App(AppStep::Activate)),
            Some("front") => self.steps.push_back(Step::App(AppStep::Front)),
            Some("back") => self.steps.push_back(Step::App(AppStep::Back)),
            Some("hide") => self.steps.push_back(Step::App(AppStep::Hide)),
            _ => {}
        }
    }

    /// Called from `raw_input_hook`: performs at most one step per frame. The first
    /// `given_again` events of the input are a pass's that showed nothing, given again
    /// (see `touch::GivenAgain`): they were looked at then, and hold the script's own
    /// events of that pass.
    pub(super) fn step(&mut self, raw: &mut egui::RawInput, given_again: usize) {
        self.read_new_lines();
        // While a script is under way the real pointer stays out of it: a mouse that
        // moves over the window between a scripted press and its release would turn
        // the click into a drag, and a check would fail for no fault of the app.
        if !self.steps.is_empty() || self.wait_until.is_some() {
            let given_again = given_again.min(raw.events.len());
            let mut new = raw.events.split_off(given_again);
            new.retain(|event| !of_a_real_pointer(event));
            raw.events.extend(new);
        }
        if let Some(until) = self.wait_until {
            if Instant::now() < until {
                return;
            }
            self.wait_until = None;
        }
        // What is pressed in a window that shows nothing (hidden, or the lock screen came
        // over it) falls on what was drawn last, not on what the script has opened since:
        // the script waits for the window.
        let presses = matches!(
            self.steps.front(),
            Some(Step::Input(..) | Step::Gesture(..))
        );
        if presses && !shows_something(raw) {
            return;
        }
        match self.steps.pop_front() {
            Some(Step::Input(events, modifiers)) => {
                self.gesture_time = None;
                raw.events.push(Event::ModifiersChanged(modifiers));
                raw.events.extend(events);
            }
            Some(Step::Gesture(events, modifiers)) => {
                // Never ahead of the real clock (egui requires monotonic time), but at
                // most 20 ms after the previous gesture step when frames arrive slowly.
                let time = match (self.gesture_time, raw.time) {
                    (Some(previous), Some(now)) if now - previous > 0.05 => Some(previous + 0.02),
                    (_, now) => now,
                };
                self.gesture_time = time;
                raw.time = time;
                raw.events.push(Event::ModifiersChanged(modifiers));
                raw.events.extend(events);
            }
            Some(Step::Wait(ms)) => {
                self.gesture_time = None;
                self.wait_until = Some(Instant::now() + Duration::from_millis(ms));
            }
            Some(Step::App(step)) => {
                self.gesture_time = None;
                self.app_steps.push(step);
            }
            None => self.gesture_time = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(steps: Vec<Step>) -> Automation {
        Automation {
            path: PathBuf::new(),
            offset: 0,
            partial: String::new(),
            steps: steps.into(),
            wait_until: None,
            gesture_time: None,
            app_steps: Vec::new(),
        }
    }

    fn frame(events: Vec<Event>) -> egui::RawInput {
        egui::RawInput {
            events,
            ..Default::default()
        }
    }

    fn moves(raw: &egui::RawInput) -> Vec<Pos2> {
        raw.events
            .iter()
            .filter_map(|event| match event {
                Event::PointerMoved(at) => Some(*at),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_real_pointer_stays_out_of_a_script_that_is_under_way() {
        let at = pos2(10.0, 10.0);
        let elsewhere = pos2(300.0, 200.0);
        let none = Modifiers::NONE;
        let mut channel = channel(vec![
            Step::Input(vec![Event::PointerMoved(at)], none),
            Step::Input(vec![button(at, PointerButton::Primary, true, none)], none),
            Step::Wait(30),
            Step::Input(vec![button(at, PointerButton::Primary, false, none)], none),
        ]);
        let typed = Event::Text("a".to_owned());

        // The script's own move is there, the mouse's is not; a key that was typed stays.
        let mut raw = frame(vec![Event::PointerMoved(elsewhere), typed.clone()]);
        channel.step(&mut raw, 0);
        assert_eq!(moves(&raw), [at]);
        assert!(raw.events.contains(&typed));

        // Between the press and its release, and while the script waits, nothing of the
        // mouse comes through: neither a move nor its leaving the window.
        let mut raw = frame(vec![Event::PointerMoved(elsewhere)]);
        channel.step(&mut raw, 0);
        assert!(moves(&raw).is_empty());
        assert!(
            raw.events
                .iter()
                .any(|e| matches!(e, Event::PointerButton { pressed: true, .. }))
        );
        let mut raw = frame(vec![Event::PointerMoved(elsewhere), Event::PointerGone]);
        channel.step(&mut raw, 0);
        assert!(raw.events.is_empty(), "the wait begins: {:?}", raw.events);
        let mut raw = frame(vec![Event::PointerMoved(elsewhere)]);
        channel.step(&mut raw, 0);
        assert!(raw.events.is_empty(), "still waiting: {:?}", raw.events);
        std::thread::sleep(Duration::from_millis(40));
        let mut raw = frame(vec![Event::PointerMoved(elsewhere)]);
        channel.step(&mut raw, 0);
        assert!(moves(&raw).is_empty());
        assert!(
            raw.events
                .iter()
                .any(|e| matches!(e, Event::PointerButton { pressed: false, .. }))
        );

        // With the script done the mouse is the listener's again.
        let mut raw = frame(vec![Event::PointerMoved(elsewhere)]);
        channel.step(&mut raw, 0);
        assert_eq!(moves(&raw), [elsewhere]);
    }

    /// Nothing is pressed in a window that shows nothing (hidden, or the lock screen came
    /// over it): what is pressed there was not drawn yet. The script waits for the window;
    /// what is not the pointer's or the keyboard's goes on (it may be what brings the
    /// window back).
    #[test]
    fn nothing_is_pressed_in_a_window_that_shows_nothing() {
        let at = pos2(10.0, 10.0);
        let none = Modifiers::NONE;
        let shown = |shown: bool, events: Vec<Event>| {
            let mut raw = frame(events);
            let window = egui::ViewportInfo {
                occluded: Some(!shown),
                ..Default::default()
            };
            raw.viewports.insert(raw.viewport_id, window);
            raw
        };
        let press = |pressed| button(at, PointerButton::Primary, pressed, none);
        let mut channel = channel(vec![
            Step::App(AppStep::Front),
            Step::Input(vec![Event::PointerMoved(at)], none),
            Step::Gesture(vec![press(true)], none),
            Step::Gesture(vec![press(false)], none),
        ]);

        for _ in 0..3 {
            let mut raw = shown(false, Vec::new());
            channel.step(&mut raw, 0);
            assert!(raw.events.is_empty(), "nothing is there: {:?}", raw.events);
        }
        assert_eq!(
            channel.app_steps.len(),
            1,
            "the window was asked to the front"
        );
        // Back, and covered again between the press and its release.
        let mut raw = shown(true, Vec::new());
        channel.step(&mut raw, 0);
        assert_eq!(moves(&raw), [at]);
        let mut raw = shown(true, Vec::new());
        channel.step(&mut raw, 0);
        assert!(raw.events.contains(&press(true)));
        let mut raw = shown(false, vec![Event::PointerGone]);
        channel.step(&mut raw, 0);
        assert!(raw.events.is_empty(), "neither here: {:?}", raw.events);
        let mut raw = shown(true, Vec::new());
        channel.step(&mut raw, 0);
        assert!(raw.events.contains(&press(false)));
    }

    /// The input of a pass that showed nothing comes again in front of the next pass's
    /// (eframe keeps it): what was let through then (the script's own events, a release
    /// put in for a finger the system took) stays; only what is new is looked at.
    #[test]
    fn what_a_hidden_pass_let_through_is_not_taken_out_again() {
        let at = pos2(10.0, 10.0);
        let elsewhere = pos2(300.0, 200.0);
        let none = Modifiers::NONE;
        let mut channel = channel(vec![Step::Wait(1000)]);
        let given = vec![
            button(at, PointerButton::Primary, false, none),
            Event::PointerGone,
        ];
        let mut events = given.clone();
        events.push(Event::PointerMoved(elsewhere));
        let mut raw = frame(events);
        channel.step(&mut raw, given.len());
        assert_eq!(
            raw.events, given,
            "kept as it was, the mouse's move left out"
        );
    }
}
