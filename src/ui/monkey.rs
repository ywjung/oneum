//! The whole app, driven at random without a window: a hand that presses whatever is on
//! the screen, types, drags, scrolls, resizes, opens menus, while songs play and files
//! come and go. What must hold whatever it does: nothing panics on any thread, no pass
//! hangs, no two controls share an identity, no nonsense is written on the screen, a
//! screen that is left alone comes to rest, and what the app shows is what it keeps
//! (settings and library, opened again).
//!
//! A longer search: `ONEUM_MONKEY_SEEDS=100-160 ONEUM_MONKEY_STEPS=4000 cargo nextest run
//! monkey`. `ONEUM_MONKEY_LOG=1` tells every step.
use super::*;
use crate::testing::Noise;
use eframe::App as _;
use eframe::egui::accesskit::{Role, TreeUpdate};
use eframe::egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Vec2, pos2, vec2};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "../../tests/net_support/mod.rs"]
mod net_support;

thread_local! {
    /// The files the next dialogs of the system are answered with.
    static PICKS: RefCell<Option<Picks>> = const { RefCell::new(None) };
}

/// The media servers a search of the network finds.
static SERVERS: Mutex<Vec<crate::net::ssdp::Found>> = Mutex::new(Vec::new());

/// Stands in for the search of the network the test runs in, which is asked nothing.
pub(super) fn servers() -> Vec<crate::net::ssdp::Found> {
    SERVERS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What the hand is after for a while: a window or a page it opens again whenever it
/// has gone.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mood {
    Anything,
    Relink,
    Duplicates,
    Correct,
    Smart,
    Settings,
    Queue,
    Info,
    Network,
    Lists,
    /// What the menus of songs, albums and playlists do.
    Songs,
    /// Files that are chosen: what is brought in and written out.
    Files,
    /// A sound of the listener's own: the bands of a correction, a device's settings.
    Tune,
}

/// What there is to choose in a dialog: the folder the test's files are in.
struct Picks {
    root: PathBuf,
    noise: Noise,
}

/// Stands in for the dialog `request` describes: somebody who chooses something that
/// fits it, now and then nothing or something that does not.
pub(super) fn pick(request: &PickRequest) -> Option<Vec<PathBuf>> {
    PICKS.with_borrow_mut(|picks| {
        let Picks { root, noise } = picks.as_mut()?;
        let files = [
            "songs.m3u8",
            "phones.txt",
            "room.wav",
            "Library.xml",
            "data.json",
        ];
        let one = root.join("files").join(files[noise.below(files.len())]);
        Some(match &request.kind {
            _ if noise.below(8) == 0 => Vec::new(),
            PickKind::Folder | PickKind::FolderInPlace => {
                vec![root.join(["music", "music/B", "more"][noise.below(3)])]
            }
            PickKind::Files => vec![root.join("more/loose.wav"), one],
            PickKind::File => vec![one],
            PickKind::SaveAs(name) => vec![root.join("saved").join(name)],
        })
    })
}

/// A control as a screen reader is told of it.
#[derive(Clone, Debug, PartialEq)]
struct Control {
    id: u64,
    role: Role,
    label: String,
    at: Rect,
    enabled: bool,
}

/// What panicked anywhere in the process (threads of the app catch their panics and go
/// on, which is right for a listener and would hide them here).
/// Each with the name of its thread.
static PANICS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// What panicked since this was asked last, but for the thread of another test: that one
/// has failed by it already, and failed every test after it as well when it was told to
/// them. (A test's thread has the test's name, `library::tests::…`; none of the app's is
/// named so.)
fn panicked() -> Vec<(String, String)> {
    let thread = std::thread::current();
    let own = thread.name().unwrap_or("?");
    let mut panics = std::mem::take(&mut *PANICS.lock().unwrap_or_else(|e| e.into_inner()));
    panics.retain(|(name, _)| name == own || !name.contains("::"));
    panics
}

fn watch_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            PANICS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((thread.name().unwrap_or("?").into(), info.to_string()));
            before(info);
        }));
    });
}

/// Ends the process when a pass takes too long, and says where every thread is.
struct Watchdog {
    beat: Arc<AtomicU64>,
}

impl Watchdog {
    const PATIENCE: u64 = 30;
    /// A pass this long is looked into while it goes on, where that is asked for
    /// (`ONEUM_MONKEY_SAMPLE`).
    const LONG: u64 = 1;

    fn start(log: Arc<Mutex<VecDeque<String>>>) -> Self {
        let beat = Arc::new(AtomicU64::new(1));
        let seen = Arc::downgrade(&beat);
        std::thread::spawn(move || {
            let mut last = 0;
            let mut since = Instant::now();
            let sample = std::env::var_os("ONEUM_MONKEY_SAMPLE").is_some();
            let mut sampled = 0;
            while let Some(beat) = seen.upgrade() {
                let now = beat.load(Ordering::Relaxed);
                drop(beat);
                if now != last {
                    (last, since) = (now, Instant::now());
                } else if sample && sampled != now && since.elapsed().as_secs() >= Self::LONG {
                    sampled = now;
                    let _ = std::process::Command::new("/usr/bin/sample")
                        .args([&std::process::id().to_string(), "1"])
                        .status();
                } else if since.elapsed().as_secs() > Self::PATIENCE {
                    eprintln!("a pass hangs, after:");
                    for line in log.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                        eprintln!("  {line}");
                    }
                    let _ = std::process::Command::new("/usr/bin/sample")
                        .args([&std::process::id().to_string(), "1"])
                        .status();
                    std::process::abort();
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        Self { beat }
    }
}

struct Monkey {
    app: Option<OneumApp>,
    device: Option<crate::app::headless::Device>,
    frame: eframe::Frame,
    ctx: egui::Context,
    root: PathBuf,
    phone: bool,
    noise: Noise,
    /// The window as the system has it (at a zoom of 100 %).
    size: Vec2,
    fullscreen: bool,
    time: f64,
    pointer: Pos2,
    /// The controls of the last pass, and those that were not there in the one before.
    controls: Vec<Control>,
    fresh: Vec<u64>,
    focused: u64,
    /// When the app wants to be drawn again if nothing happens.
    repaint: Duration,
    /// How many passes it has asked for none at once.
    rested: usize,
    log: Arc<Mutex<VecDeque<String>>>,
    watchdog: Watchdog,
    slowest: Duration,
    passes: u64,
    mood: Mood,
    /// The smallest the window may be made, as the app has said.
    least: Vec2,
    /// How many steps it lasts.
    mood_left: usize,
    /// What is written on the screen, and where: a row of a list is no control.
    written: Vec<(Pos2, String)>,
    /// Those words of it of which nothing is cut off.
    whole: Vec<String>,
    /// Whether the window is laid out as on Windows, wherever the test runs: the menus
    /// are in it, and lines are higher.
    as_windows: bool,
    /// A server that plays and one that keeps files, both of the test.
    media: net_support::FakeServer,
    files: net_support::HttpServer,
}

const DT: f64 = 1.0 / 60.0;

impl Monkey {
    fn new(seed: u64, phone: bool, root: &Path) -> Self {
        watch_panics();
        make_files(root);
        let mut noise = Noise::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        PICKS.set(Some(Picks {
            root: root.to_path_buf(),
            noise: Noise::new(noise.next() | 1),
        }));
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let mut monkey = Self {
            app: None,
            device: None,
            frame: eframe::Frame::_new_kittest(),
            ctx: egui::Context::default(),
            root: root.to_path_buf(),
            phone,
            size: if phone {
                vec2(393.0, 852.0)
            } else {
                vec2(1180.0, 760.0)
            },
            fullscreen: false,
            time: 1.0,
            pointer: Pos2::ZERO,
            controls: Vec::new(),
            fresh: Vec::new(),
            focused: 0,
            repaint: Duration::ZERO,
            rested: 0,
            watchdog: Watchdog::start(log.clone()),
            log,
            noise,
            slowest: Duration::ZERO,
            passes: 0,
            mood: Mood::Anything,
            mood_left: 0,
            least: vec2(760.0, 480.0),
            written: Vec::new(),
            whole: Vec::new(),
            as_windows: !phone && seed.is_multiple_of(2),
            media: media_server(),
            files: file_server(),
        };
        *SERVERS.lock().unwrap_or_else(|e| e.into_inner()) = vec![crate::net::ssdp::Found {
            location: monkey.media.location(),
            usn: "uuid:test".into(),
        }];
        monkey.start();
        monkey
    }

    /// Starts the app over its data folder (again).
    fn start(&mut self) {
        let lang = [Lang::Ko, Lang::En][self.noise.below(2)];
        let (startup, device) = crate::app::headless::start(&self.root.join("profile"), lang);
        self.ctx = egui::Context::default();
        self.ctx.enable_accesskit();
        // (A hint beside the pointer lies over whatever is there.)
        self.ctx
            .all_styles_mut(|style| style.interaction.tooltip_delay = f32::INFINITY);
        let cc = eframe::CreationContext::_new_kittest(self.ctx.clone());
        let mut app = OneumApp::new(&cc, startup);
        if self.phone {
            app.phone_mode = true;
            theme::install(&self.ctx, true);
        }
        if self.as_windows {
            app.window_menu = true;
        }
        self.app = Some(app);
        self.device = Some(device);
        self.controls.clear();
        self.time = 1.0;
        self.say(format!("start in {lang:?}"));
        self.passes(3);
        if self.as_windows {
            self.raise_lines(1.33);
        }
    }

    fn app(&mut self) -> &mut OneumApp {
        self.app.as_mut().expect("the app runs")
    }

    fn say(&self, what: String) {
        if std::env::var_os("ONEUM_MONKEY_LOG").is_some() {
            eprintln!("{what}");
        }
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        if log.len() >= 60 {
            log.pop_front();
        }
        log.push_back(what);
    }

    fn fail(&self, what: &str) -> ! {
        eprintln!("the last steps:");
        for line in self.log.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            eprintln!("  {line}");
        }
        panic!("{what}");
    }

    /// Makes every line this many times as high as its letters are large, where they are
    /// not that high already. (The letters grow with them.)
    fn raise_lines(&mut self, to: f32) {
        let font = egui::FontId::proportional(100.0);
        let now = self.ctx.fonts_mut(|fonts| fonts.row_height(&font)) / 100.0;
        let mut fonts = self.ctx.fonts(|fonts| fonts.definitions().clone());
        for data in fonts.font_data.values_mut() {
            Arc::make_mut(data).tweak.scale *= (to / now).max(1.0);
        }
        self.ctx.set_fonts(fonts);
        self.passes(2);
        let now = self.ctx.fonts_mut(|fonts| fonts.row_height(&font)) / 100.0;
        assert!(now > to - 0.02, "{now}");
    }

    fn screen(&self) -> Rect {
        let zoom = self.ctx.zoom_factor();
        Rect::from_min_size(Pos2::ZERO, self.size / zoom)
    }

    /// One pass with these events, as eframe makes it.
    fn pass(&mut self, events: Vec<Event>) {
        self.pass_seen(events, true);
    }

    fn pass_seen(&mut self, events: Vec<Event>, visible: bool) {
        self.watchdog.beat.fetch_add(1, Ordering::Relaxed);
        self.time += DT;
        self.passes += 1;
        let screen = self.screen();
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            max_texture_side: Some(8192),
            time: Some(self.time),
            predicted_dt: DT as f32,
            events,
            focused: true,
            ..Default::default()
        };
        raw.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: Some(2.0),
                inner_rect: Some(screen),
                outer_rect: Some(screen),
                fullscreen: Some(self.fullscreen),
                focused: Some(true),
                occluded: Some(!visible),
                ..Default::default()
            },
        );
        let began = Instant::now();
        let (ctx, frame) = (self.ctx.clone(), &mut self.frame);
        let app = self.app.as_mut().expect("the app runs");
        app.raw_input_hook(&ctx, &mut raw);
        let mut commands;
        if visible {
            let mut output = ctx.run_ui(raw, |ui| {
                app.logic(&ui.ctx().clone(), frame);
                app.ui(ui, frame);
            });
            // (Nothing is drawn here.)
            output.textures_delta.clear();
            let root = output
                .viewport_output
                .get_mut(&egui::ViewportId::ROOT)
                .expect("the window");
            self.repaint = root.repaint_delay;
            commands = std::mem::take(&mut root.commands);
            let update = output.platform_output.accesskit_update.take();
            self.look(update);
            self.written.clear();
            self.whole.clear();
            let mut lines: Vec<Line> = Vec::new();
            for shape in &output.shapes {
                let seen = shape.clip_rect.intersect(self.screen());
                self.read(&shape.shape, seen);
                lay_out(&mut lines, &shape.shape, seen);
            }
            // (What moves, a page that slides in, passes over other things.)
            match self.repaint > Duration::ZERO {
                true => self.rested += 1,
                false => self.rested = 0,
            }
            if self.rested > 2 {
                self.look_at_lines(&lines);
            }
        } else {
            let mut output = ctx.run_logic(&raw, |ctx| app.logic(ctx, frame));
            commands = output
                .viewport_commands
                .remove(&egui::ViewportId::ROOT)
                .unwrap_or_default();
        }
        if visible {
            self.look_at_places();
        }
        let took = began.elapsed();
        self.slowest = self.slowest.max(took);
        if took > Duration::from_secs(1) {
            let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            let steps: Vec<&String> = log.iter().rev().take(4).collect();
            eprintln!("SLOW {took:?} after {steps:#?}");
        }
        for command in commands.drain(..) {
            match command {
                egui::ViewportCommand::InnerSize(size) => {
                    self.size = size * self.ctx.zoom_factor();
                }
                egui::ViewportCommand::MinInnerSize(size) => {
                    self.least = size * self.ctx.zoom_factor();
                }
                egui::ViewportCommand::Fullscreen(on) => self.fullscreen = on,
                _ => {}
            }
        }
        let panics = panicked();
        if !panics.is_empty() {
            self.fail(&format!("panicked: {panics:#?}"));
        }
    }

    fn passes(&mut self, count: usize) {
        for _ in 0..count {
            self.pass(Vec::new());
        }
    }

    /// Takes in what a screen reader is told of the pass.
    fn look(&mut self, update: Option<TreeUpdate>) {
        let Some(update) = update else { return };
        self.focused = update.focus.0;
        let screen = self.screen();
        let controls: Vec<Control> = update
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                let role = node.role();
                if !matches!(
                    role,
                    Role::Button
                        | Role::CheckBox
                        | Role::RadioButton
                        | Role::ComboBox
                        | Role::Slider
                        | Role::SpinButton
                        | Role::TextInput
                        | Role::MultilineTextInput
                        | Role::SearchInput
                        | Role::PasswordInput
                        | Role::Link
                        | Role::MenuItem
                        | Role::ListItem
                        | Role::Row
                        | Role::Cell
                        | Role::Tab
                        | Role::Switch
                        | Role::Image
                ) {
                    return None;
                }
                let b = node.bounds()?;
                let at = Rect::from_min_max(
                    pos2(b.x0 as f32, b.y0 as f32),
                    pos2(b.x1 as f32, b.y1 as f32),
                )
                .intersect(screen);
                (at.width() > 1.0 && at.height() > 1.0).then(|| Control {
                    id: id.0,
                    role,
                    label: node
                        .label()
                        .or_else(|| node.value())
                        .unwrap_or_default()
                        .to_string(),
                    at,
                    enabled: !node.is_disabled(),
                })
            })
            .collect();
        // (A screen reader says what a control is by its name alone.)
        for control in &controls {
            let named = !matches!(control.role, Role::Row | Role::Cell | Role::Image);
            if named && control.label.trim().is_empty() {
                self.fail(&format!(
                    "{:?} at {:?} has no name (in {:?}, {:?})",
                    control.role,
                    control.at,
                    self.app.as_ref().map(|app| app.nav.clone()),
                    self.mood
                ));
            }
        }
        self.fresh = controls
            .iter()
            .filter(|c| !self.controls.iter().any(|b| b.id == c.id))
            .map(|c| c.id)
            .collect();
        self.controls = controls;
    }

    /// Looks at where the controls are, on a screen at rest: none lies on another, and
    /// none is cut off at a side.
    fn look_at_places(&self) {
        if self.repaint < Duration::from_millis(400) {
            return;
        }
        // (A window smaller than the app lets it be made: only not to panic. And a
        // player that is being pulled down lies over the page it uncovers.)
        let small = self.size.x < self.least.x - 1.0 || self.size.y < self.least.y - 1.0;
        if (!self.phone && small) || self.ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let mini = self.app.as_ref().is_some_and(|app| app.mini.is_some());
        // (What a finger can press reaches a little beyond what is drawn of it.)
        let overlap = if self.phone { 11.0 } else { 3.0 };
        let placed: Vec<(Control, egui::LayerId, Rect, Rect)> = self.ctx.viewport(|v| {
            self.controls
                .iter()
                .filter(|c| !matches!(c.role, Role::Image | Role::Link))
                .filter_map(|c| {
                    let id = v
                        .prev_pass
                        .widgets
                        .layers()
                        .flat_map(|(layer, rects)| rects.iter().map(move |w| (layer, w)))
                        .find(|(_, w)| w.id.value() == c.id)?;
                    Some((c.clone(), *id.0, id.1.rect, id.1.interact_rect))
                })
                .collect()
        });
        for (n, (a, layer, whole, seen)) in placed.iter().enumerate() {
            if whole.left() < seen.left() - 3.0 || whole.right() > seen.right() + 3.0 {
                let what = format!(
                    "CUT {:?} {:?} {whole:?} seen {seen:?} in {:?} zoom {} mini {mini}",
                    a.role,
                    a.label,
                    self.size,
                    self.ctx.zoom_factor()
                );
                self.fail(&what);
            }
            for (b, other, _, at) in &placed[n + 1..] {
                let both = seen.intersect(*at);
                if layer == other
                    && both.width() > overlap
                    && both.height() > overlap
                    && !seen.expand(1.0).contains_rect(*at)
                    && !at.expand(1.0).contains_rect(*seen)
                {
                    let what = format!(
                        "OVERLAP {:?} {:?} {seen:?} and {:?} {:?} {at:?} in {:?} zoom {} mini {mini}",
                        a.role,
                        a.label,
                        b.role,
                        b.label,
                        self.size,
                        self.ctx.zoom_factor()
                    );
                    self.fail(&what);
                }
            }
        }
    }

    /// No words are written over other words.
    fn look_at_lines(&mut self, lines: &[Line]) {
        let small = self.size.x < self.least.x - 1.0 || self.size.y < self.least.y - 1.0;
        if (!self.phone && small) || self.ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        // (A small menu, a notice, what is dragged: they lie over what is below them.)
        let over_all = egui::Popup::is_any_open(&self.ctx) || self.app().toast.is_some();
        for (n, line) in lines.iter().enumerate() {
            let Line { at, words, under } = line;
            if let Some(under) = under.filter(|_| !over_all) {
                self.fail(&format!(
                    "UNDER {words:?} {at:?} under {under:?} in {:?} zoom {}",
                    self.size,
                    self.ctx.zoom_factor()
                ));
            }
            for Line {
                at: other,
                words: over,
                ..
            } in &lines[n + 1..]
            {
                let both = at.intersect(*other);
                if both.width() > 3.0 && both.height() > 3.0 {
                    self.fail(&format!(
                        "WORDS {words:?} {at:?} under {over:?} {other:?} in {:?} zoom {}",
                        self.size,
                        self.ctx.zoom_factor()
                    ));
                }
            }
        }
    }

    /// Reads what is written on the screen.
    fn read(&mut self, shape: &egui::Shape, seen: Rect) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| self.read(shape, seen)),
            egui::Shape::Text(text) => {
                let written = text.galley.text();
                let at = text.visual_bounding_rect().intersect(seen);
                if at.width() > 3.0 && at.height() > 3.0 {
                    let start: String = written.chars().take(24).collect();
                    if seen.contains_rect(text.visual_bounding_rect()) {
                        self.whole.push(start.clone());
                    }
                    self.written.push((at.center(), start));
                }
                for nonsense in [
                    "use of widget ID",
                    "use of Rect ID",
                    "use of ",
                    "NaN",
                    "{}",
                    "{0}",
                    "18446744073709551",
                    "4294967",
                    "--",
                    "Some(",
                ] {
                    if written.contains(nonsense)
                        && (nonsense != "use of "
                            || written.contains("First use of ")
                            || written.contains("Second use of ")
                            || written.contains("Double use of "))
                        && !self.typed_or_told(written, at.center(), nonsense)
                    {
                        let near = Rect::from_center_size(text.pos, vec2(500.0, 90.0));
                        let near: Vec<String> = self
                            .controls
                            .iter()
                            .filter(|c| c.at.intersects(near))
                            .map(|c| format!("{:?} {:?} {:?}", c.role, c.label, c.at))
                            .collect();
                        self.fail(&format!(
                            "on the screen: {written:?} at {:?}, near {near:#?}",
                            text.pos
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether these words are rightly there: a guide, a licence, or what was typed.
    fn typed_or_told(&self, written: &str, at: Pos2, nonsense: &str) -> bool {
        let typed = |c: &Control| {
            matches!(c.role, Role::TextInput | Role::SearchInput) && c.at.contains(at)
        };
        written.len() > 400
            || self.controls.iter().any(typed)
            || WORDS.iter().any(|word| word.contains(nonsense))
    }

    // ----- what the hand does -----------------------------------------------------

    fn moved(&mut self, to: Pos2) -> Event {
        self.pointer = to;
        Event::PointerMoved(to)
    }

    fn button(&self, button: PointerButton, pressed: bool, modifiers: Modifiers) -> Event {
        Event::PointerButton {
            pos: self.pointer,
            button,
            pressed,
            modifiers,
        }
    }

    fn click(&mut self, at: Pos2, button: PointerButton, modifiers: Modifiers, times: usize) {
        let there = self.moved(at);
        self.pass(vec![Event::ModifiersChanged(modifiers), there]);
        for _ in 0..times {
            let down = self.button(button, true, modifiers);
            self.pass(vec![down]);
            let up = self.button(button, false, modifiers);
            self.pass(vec![up]);
        }
        self.pass(vec![Event::ModifiersChanged(Modifiers::default())]);
        if self.phone {
            self.pass(vec![Event::PointerGone]);
        }
    }

    fn drag(&mut self, from: Pos2, to: Pos2, steps: usize, let_go: bool) {
        let there = self.moved(from);
        self.pass(vec![there]);
        let down = self.button(PointerButton::Primary, true, Modifiers::default());
        self.pass(vec![down]);
        for step in 1..=steps {
            let at = from + (to - from) * (step as f32 / steps as f32);
            let there = self.moved(at);
            self.pass(vec![there]);
        }
        if let_go {
            let up = self.button(PointerButton::Primary, false, Modifiers::default());
            self.pass(vec![up]);
            if self.phone {
                self.pass(vec![Event::PointerGone]);
            }
        } else {
            // The finger is taken away by the system, the pointer leaves the window.
            self.pass(vec![Event::PointerGone]);
            let up = self.button(PointerButton::Primary, false, Modifiers::default());
            self.pass(vec![up]);
        }
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        self.pass(vec![Event::ModifiersChanged(modifiers)]);
        for pressed in [true, false] {
            let mut events = vec![Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            }];
            if pressed && key == Key::Space && modifiers == Modifiers::default() {
                events.push(Event::Text(" ".into()));
            }
            self.pass(events);
        }
        self.pass(vec![Event::ModifiersChanged(Modifiers::default())]);
    }

    /// Something to press: what has just appeared (a menu, a window) is likelier.
    fn target(&mut self) -> Option<Control> {
        if self.controls.is_empty() {
            return None;
        }
        if !self.fresh.is_empty() && self.noise.below(2) == 0 {
            let id = self.fresh[self.noise.below(self.fresh.len())];
            if let Some(control) = self.controls.iter().find(|c| c.id == id) {
                return Some(control.clone());
            }
        }
        // Any of them, or one of a kind that is chosen first: a list of two hundred rows
        // does not drown the three buttons beside it.
        if self.noise.below(2) == 0 {
            let any = self.noise.below(self.controls.len());
            return Some(self.controls[any].clone());
        }
        let mut roles: Vec<Role> = self.controls.iter().map(|c| c.role).collect();
        roles.sort_by_key(|role| format!("{role:?}"));
        roles.dedup();
        let role = roles[self.noise.below(roles.len())];
        let of_role: Vec<&Control> = self.controls.iter().filter(|c| c.role == role).collect();
        Some(of_role[self.noise.below(of_role.len())].clone())
    }

    fn somewhere(&mut self) -> Pos2 {
        let screen = self.screen();
        pos2(
            self.noise.below(screen.width() as usize) as f32,
            self.noise.below(screen.height() as usize) as f32,
        )
    }

    /// The finger of a phone, held for a while or swept across.
    fn finger(&mut self, from: Pos2, to: Pos2, held: usize, taken: bool) {
        let touch = |pos, phase| Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(1),
            phase,
            pos,
            force: None,
        };
        let there = self.moved(from);
        let down = self.button(PointerButton::Primary, true, Modifiers::default());
        self.pass(vec![touch(from, egui::TouchPhase::Start), there, down]);
        // (A long press is one of 0.8 seconds.)
        for _ in 0..held {
            self.time += 0.1;
            self.pass(Vec::new());
        }
        if from != to {
            for step in 1..=8 {
                let at = from + (to - from) * (step as f32 / 8.0);
                let there = self.moved(at);
                self.pass(vec![touch(at, egui::TouchPhase::Move), there]);
            }
        }
        if taken {
            self.pass(vec![
                touch(to, egui::TouchPhase::Cancel),
                Event::PointerGone,
            ]);
        } else {
            let up = self.button(PointerButton::Primary, false, Modifiers::default());
            self.pass(vec![
                touch(to, egui::TouchPhase::End),
                up,
                Event::PointerGone,
            ]);
        }
    }

    /// Goes back to what it is after.
    fn follow_mood(&mut self) {
        if self.mood_left == 0 {
            const MOODS: [Mood; 17] = [
                Mood::Anything,
                Mood::Anything,
                Mood::Anything,
                Mood::Relink,
                Mood::Duplicates,
                Mood::Correct,
                Mood::Smart,
                Mood::Settings,
                Mood::Queue,
                Mood::Info,
                Mood::Network,
                Mood::Network,
                Mood::Lists,
                Mood::Songs,
                Mood::Songs,
                Mood::Files,
                Mood::Tune,
            ];
            self.mood = MOODS[self.noise.below(MOODS.len())];
            self.mood_left = 30 + self.noise.below(60);
            self.say(format!("in the mood for {:?}", self.mood));
            if self.mood == Mood::Relink {
                // Songs that are elsewhere now: the folder has another name.
                let music = self.root.join("music");
                let _ = std::fs::rename(music.join("B"), music.join("D"));
                self.app().core.library.rescan();
            }
        }
        self.mood_left -= 1;
        self.answer();
        match self.mood {
            Mood::Songs if self.mood_left.is_multiple_of(3) => return self.songs(),
            Mood::Files if self.mood_left.is_multiple_of(5) => return self.chosen_files(),
            Mood::Correct | Mood::Duplicates if self.mood_left % 5 == 3 => {
                return self.window_script();
            }
            _ => {}
        }
        if !self.mood_left.is_multiple_of(10) {
            return;
        }
        let panel = self.app().settings.right_panel;
        let menu = match self.mood {
            Mood::Anything | Mood::Songs | Mood::Files => return,
            Mood::Tune => return self.tune(),
            Mood::Relink => MenuAction::RelinkMissing,
            Mood::Duplicates => MenuAction::Duplicates,
            Mood::Correct => MenuAction::SongCorrect,
            Mood::Smart => MenuAction::NewSmartPlaylist,
            Mood::Settings => MenuAction::Settings,
            Mood::Queue if panel == RightPanel::Queue => return,
            Mood::Queue => MenuAction::ToggleQueue,
            Mood::Info if panel == RightPanel::Info => return,
            Mood::Info => MenuAction::ToggleInfo,
            Mood::Network => return self.network(),
            Mood::Lists => {
                let app = self.app();
                let key = app
                    .core
                    .library
                    .snapshot()
                    .tracks
                    .first()
                    .map(|t| t.album_key);
                let nav = [
                    Nav::Songs,
                    Nav::Albums,
                    Nav::Artists,
                    Nav::Genres,
                    Nav::Composers,
                    Nav::Stats,
                    Nav::Recent,
                    Nav::Favorites,
                    Nav::Folder(PathBuf::new()),
                    Nav::Album(key.unwrap_or(1)),
                ][self.noise.below(10)]
                .clone();
                self.say(format!("to {nav:?}"));
                self.app().go(nav);
                self.passes(2);
                return;
            }
        };
        self.say(format!("menu {menu:?}"));
        let dispatch = self.app().menu_dispatch.clone().expect("a menu");
        dispatch(menu);
        self.passes(3);
    }

    /// A question that is asked is answered now and then, and what a notice offers is
    /// taken: by chance alone neither would often be pressed.
    fn answer(&mut self) {
        if self.noise.below(6) != 0 {
            return;
        }
        if self.app().dialog.is_some() {
            self.say("Return in the question".into());
            self.key(Key::Enter, Modifiers::default());
            return;
        }
        let offer = |toast: &Toast| toast.action.as_ref().map(|(name, _)| name.to_string());
        let Some(name) = self.app().toast.as_ref().and_then(offer) else {
            return;
        };
        if let Some(button) = self.controls.iter().find(|c| c.label == name).cloned() {
            self.say(format!("what the notice offers: {name:?}"));
            self.click(
                button.at.center(),
                PointerButton::Primary,
                Modifiers::default(),
                1,
            );
        }
    }

    /// One of the things the menus of songs, albums and playlists do.
    fn songs(&mut self) {
        let library = self.app().core.library.clone();
        let snap = library.snapshot();
        if snap.tracks.is_empty() {
            return;
        }
        let some: Vec<TrackId> = (0..1 + self.noise.below(4))
            .map(|_| snap.tracks[self.noise.below(snap.tracks.len())].id)
            .collect();
        let one = some[0];
        let lists = library.playlists();
        let list = lists
            .get(self.noise.below(lists.len().max(1)))
            .map(|p| p.id);
        let smart = self.app().settings.smart_playlists.first();
        let smart = smart.map(|s| s.name.clone());
        let entries: Vec<i64> = list
            .map(|id| library.playlist_items(id))
            .map(|items| items.iter().map(|item| item.item_id).collect())
            .unwrap_or_default();
        let to = self.noise.below(entries.len() + 1);
        let entries: Vec<i64> = entries
            .into_iter()
            .filter(|_| self.noise.below(2) == 0)
            .collect();
        let key = snap.tracks[self.noise.below(snap.tracks.len())].album_key;
        let action = match (self.noise.below(20), list, smart) {
            (0, ..) => Action::PlayTracks(some, 0),
            (1, ..) => Action::PlaySimilar(one),
            (2, ..) => Action::PlayNext(some),
            (3, ..) => Action::Enqueue(some),
            (4 | 5, Some(list), _) => Action::AddToPlaylist(list, some),
            (6, ..) => Action::NewPlaylistWith(some),
            (7, ..) => Action::SetFavorite(some, self.noise.below(3) != 0),
            (8, ..) => Action::SetRating(some, self.noise.below(6) as u8),
            (9, ..) => Action::ShowInfo(one),
            (10, Some(list), _) => Action::RemoveFromPlaylist(list, entries),
            (11, Some(list), _) => Action::MovePlaylistItems(list, entries, to),
            (12, ..) => Action::RemoveFromLibrary(some),
            (13, Some(list), _) => Action::Go(Nav::Playlist(list)),
            (14, _, Some(name)) => Action::RenameSmart(name),
            (15, _, Some(name)) => Action::DeleteSmart(name),
            (16, _, Some(name)) => Action::EditSmart(name),
            (17, ..) => Action::ShowDuplicates(Some(one)),
            (18, ..) => Action::CorrectSongs(some),
            (_, Some(list), _) if self.noise.below(2) == 0 => {
                Action::TogglePin(Pin::Playlist(list))
            }
            _ => Action::TogglePin(Pin::Album(key)),
        };
        self.say(format!("as a menu does: {}", told(&action)));
        self.app().apply(action);
        self.passes(2);
    }

    /// Something is chosen in a file dialog.
    fn chosen_files(&mut self) {
        let list = self.app().core.library.playlists().first().map(|p| p.id);
        let (files, saved) = (self.root.join("files"), self.root.join("saved"));
        let (purpose, path) = match self.noise.below(12) {
            0 | 1 => (PickFor::ExportData, saved.join("data.json")),
            2 | 3 => (PickFor::ImportData, saved.join("data.json")),
            4 => (PickFor::ImportData, files.join("data.json")),
            5 => (PickFor::Playlist, files.join("songs.m3u8")),
            6 => (PickFor::Playlist, saved.join("list.m3u8")),
            7 => match list {
                Some(list) => (PickFor::ExportPlaylist(list), saved.join("list.m3u8")),
                None => (PickFor::MusicFolder, self.root.join("more")),
            },
            8 => (PickFor::AppleLibrary, files.join("Library.xml")),
            9 => (PickFor::SaveLog, saved.join("log.txt")),
            10 => (PickFor::Open, self.root.join("more/loose.wav")),
            _ => (PickFor::MusicFolder, self.root.join("music/B")),
        };
        let name = path.file_name().unwrap_or_default().to_os_string();
        self.say(format!("chosen {name:?}"));
        self.app().picked(purpose, vec![path]);
        self.passes(3);
    }

    /// The window of the mood is used as somebody uses it who knows what they want.
    fn window_script(&mut self) {
        let n = self.noise.below(3);
        let command = if self.mood == Mood::Correct {
            const FIELDS: [&str; 5] = ["album", "album_artist", "genre", "year", "title"];
            let field = FIELDS[self.noise.below(FIELDS.len())];
            let text = ["", "First", "1984", "둘째", "Who; Whom"][self.noise.below(5)];
            match self.noise.below(8) {
                0 => "first_album".to_string(),
                1..=3 => format!("set {field} {text}"),
                4 => format!("file {field}"),
                5 => format!("keep {field}"),
                _ => "apply".into(),
            }
        } else {
            match self.noise.below(6) {
                0 | 1 => format!("choose {n}"),
                2 | 3 => format!("remove {n}"),
                4 => "confirm".into(),
                _ => "back".into(),
            }
        };
        self.say(format!("in the window: {command}"));
        match self.mood {
            Mood::Correct => self.app().correct_script(&command),
            _ => self.app().duplicates_script(&command),
        }
        self.passes(3);
    }

    /// A correction of the listener's own is made, a device gets its own sound.
    fn tune(&mut self) {
        let what = self.noise.below(4);
        self.say(format!("sound of one's own: {what}"));
        let app = self.app();
        app.settings_open = true;
        app.settings_tab = settings_window::Tab::Playback;
        match what {
            0 => app.peq_edit_begin(false),
            1 => app.peq_edit_begin(true),
            _ => {
                app.sound_device = Some(SoundDevice {
                    id: format!("device-{what}"),
                    name: "Headphones".into(),
                });
                app.set_device_own_sound(!app.device_has_own_sound());
            }
        }
        self.passes(3);
    }

    /// Something of the network page.
    fn network(&mut self) {
        let dlna = self.media.location();
        let folder = self.files.url("/dav/");
        let n = self.noise.below(3);
        let command = match self.noise.below(11) {
            0 => format!("add {dlna}"),
            1 | 2 => format!("folder-add {folder}"),
            3 => format!("folder-open {n}"),
            4 | 5 => format!("open {n}"),
            6 => "up".into(),
            7 => format!("saved {n}"),
            8 | 9 => ["keep", "keep-yes", "keep-yes", "keep-stop", "keep-delete"]
                [self.noise.below(5)]
            .into(),
            _ => ["reload", "folder-forget 0", "forget 0", "add 127.0.0.1:1"][self.noise.below(4)]
                .into(),
        };
        self.say(format!("network {command}"));
        self.app().go(Nav::Network);
        self.app().network_script(&command);
        // (The answer comes by a thread of its own.)
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(4));
            self.passes(1);
        }
    }

    fn step(&mut self) {
        self.follow_mood();
        let what = self.noise.below(100);
        if self.phone && what < 50 && self.noise.below(3) == 0 {
            let Some(control) = self.target() else { return };
            let from = control.at.center();
            let held = [0, 0, 10][self.noise.below(3)];
            let to = match self.noise.below(3) {
                0 => self.somewhere(),
                _ => from,
            };
            let taken = self.noise.below(8) == 0;
            self.say(format!(
                "finger on {:?} {:?} at {from:?} for {held} → {to:?}, taken {taken}",
                control.role, control.label
            ));
            self.finger(from, to, held, taken);
            return;
        }
        if self.noise.below(6) == 0 && !self.written.is_empty() {
            let (at, words) = self.written[self.noise.below(self.written.len())].clone();
            match self.noise.below(6) {
                0 | 1 if self.phone => {
                    self.say(format!("finger held on the words {words:?} at {at:?}"));
                    self.finger(at, at, 10, false);
                }
                0 | 1 => {
                    self.say(format!("menu of the words {words:?} at {at:?}"));
                    self.click(at, PointerButton::Secondary, Modifiers::default(), 1);
                }
                2 => {
                    let far = self.noise.below(self.written.len());
                    let to = self.written[far].0;
                    self.say(format!("drag of the words {words:?} {at:?} → {to:?}"));
                    self.drag(at, to, 6, true);
                }
                n => {
                    let modifiers = match self.noise.below(5) {
                        0 => Modifiers::COMMAND,
                        1 => Modifiers::SHIFT,
                        _ => Modifiers::default(),
                    };
                    let times = if n == 3 { 2 } else { 1 };
                    self.say(format!(
                        "click ×{times} {modifiers:?} on the words {words:?} at {at:?}"
                    ));
                    self.click(at, PointerButton::Primary, modifiers, times);
                }
            }
            self.passes(1);
            return;
        }
        match what {
            0..=39 => {
                let Some(control) = self.target() else { return };
                let modifiers = match self.noise.below(12) {
                    0 => Modifiers::COMMAND,
                    1 => Modifiers::SHIFT,
                    _ => Modifiers::default(),
                };
                let button = match self.noise.below(8) {
                    0 => PointerButton::Secondary,
                    _ => PointerButton::Primary,
                };
                let times = if self.noise.below(8) == 0 { 2 } else { 1 };
                self.say(format!(
                    "{button:?} ×{times} {modifiers:?} on {:?} {:?} at {:?}",
                    control.role,
                    control.label,
                    control.at.center()
                ));
                self.click(control.at.center(), button, modifiers, times);
            }
            40..=43 => {
                let at = self.somewhere();
                self.say(format!("click at {at:?}"));
                self.click(at, PointerButton::Primary, Modifiers::default(), 1);
            }
            44..=50 => {
                let from = self.target().map_or(Pos2::ZERO, |c| c.at.center());
                let to = match self.target() {
                    Some(control) if self.noise.below(2) == 0 => control.at.center(),
                    _ => self.somewhere(),
                };
                let steps = 1 + self.noise.below(8);
                let let_go = self.noise.below(6) != 0;
                self.say(format!(
                    "drag {from:?} → {to:?} in {steps}, let go {let_go}"
                ));
                self.drag(from, to, steps, let_go);
            }
            51..=58 => {
                let at = match self.target() {
                    Some(control) => control.at.center(),
                    None => self.somewhere(),
                };
                let far = [-4000.0, -300.0, -60.0, 60.0, 300.0, 4000.0][self.noise.below(6)];
                let sideways = self.noise.below(8) == 0;
                self.say(format!("scroll {far} at {at:?}"));
                let there = self.moved(at);
                self.pass(vec![
                    there,
                    Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        source: egui::MouseWheelSource::Unknown,
                        delta: if sideways {
                            vec2(far, 0.0)
                        } else {
                            vec2(0.0, far)
                        },
                        phase: egui::TouchPhase::Move,
                        modifiers: Modifiers::default(),
                    },
                ]);
                self.passes(3);
            }
            59..=76 => {
                const KEYS: [Key; 26] = [
                    Key::ArrowDown,
                    Key::ArrowUp,
                    Key::ArrowLeft,
                    Key::ArrowRight,
                    Key::Enter,
                    Key::Escape,
                    Key::Escape,
                    Key::Tab,
                    Key::Tab,
                    Key::Space,
                    Key::Backspace,
                    Key::Delete,
                    Key::Home,
                    Key::End,
                    Key::PageUp,
                    Key::PageDown,
                    Key::A,
                    Key::F,
                    Key::Z,
                    Key::L,
                    Key::N,
                    Key::I,
                    Key::Plus,
                    Key::Minus,
                    Key::Num0,
                    Key::OpenBracket,
                ];
                let key = KEYS[self.noise.below(KEYS.len())];
                let modifiers = match self.noise.below(6) {
                    0 => Modifiers::COMMAND,
                    1 => Modifiers::SHIFT,
                    2 if self.noise.below(3) == 0 => Modifiers::ALT,
                    _ => Modifiers::default(),
                };
                let times = if self.noise.below(6) == 0 { 6 } else { 1 };
                self.say(format!("key {key:?} {modifiers:?} ×{times}"));
                for _ in 0..times {
                    self.key(key, modifiers);
                }
            }
            77..=82 => {
                let word = WORDS[self.noise.below(WORDS.len())];
                // (Nothing typed here is looked up on a network: see `WORDS`.)
                self.say(format!("type {word:?}"));
                match self.noise.below(3) {
                    0 => self.pass(vec![Event::Paste(word.to_string())]),
                    1 => {
                        self.pass(vec![Event::Ime(egui::ImeEvent::Preedit {
                            text: word.to_string(),
                            active_range_chars: None,
                        })]);
                        self.pass(vec![Event::Ime(egui::ImeEvent::Commit(word.to_string()))]);
                    }
                    _ => self.pass(vec![Event::Text(word.to_string())]),
                }
            }
            83..=87 => {
                const MENU: [MenuAction; 34] = [
                    MenuAction::PlayPause,
                    MenuAction::Next,
                    MenuAction::Previous,
                    MenuAction::SeekForward,
                    MenuAction::SeekBack,
                    MenuAction::StopAfterCurrent,
                    MenuAction::RepeatSection,
                    MenuAction::SleepTimer(30),
                    MenuAction::VolumeUp,
                    MenuAction::VolumeDown,
                    MenuAction::ToggleShuffle,
                    MenuAction::CycleRepeat,
                    MenuAction::Rescan,
                    MenuAction::Settings,
                    MenuAction::NewPlaylist,
                    MenuAction::NewSmartPlaylist,
                    MenuAction::RelinkMissing,
                    MenuAction::Duplicates,
                    MenuAction::SongCorrect,
                    MenuAction::ImportPlaylist,
                    MenuAction::Find,
                    MenuAction::GoToCurrent,
                    MenuAction::ToggleQueue,
                    MenuAction::ToggleInfo,
                    MenuAction::ToggleMeter,
                    MenuAction::MiniPlayer,
                    MenuAction::Equalizer,
                    MenuAction::ToggleMute,
                    MenuAction::PlaylistRename,
                    MenuAction::PlaylistDelete,
                    MenuAction::SongPlay,
                    MenuAction::SongPlaySimilar,
                    MenuAction::SongToggleFavorite,
                    MenuAction::SongInfo,
                ];
                let action = MENU[self.noise.below(MENU.len())];
                self.say(format!("menu {action:?}"));
                let dispatch = self.app().menu_dispatch.clone().expect("a menu");
                dispatch(action);
                self.passes(2);
            }
            88..=89 if !self.phone => {
                // (Now and then smaller than the app lets a window be made.)
                let least = match self.noise.below(3) {
                    0 => vec2(320.0, 240.0),
                    _ => self.least.ceil(),
                };
                self.size =
                    least + vec2(self.noise.below(900) as f32, self.noise.below(600) as f32);
                self.say(format!("window {:?}", self.size));
                self.passes(2);
            }
            88..=89 => {
                self.size = [
                    vec2(393.0, 852.0),
                    vec2(852.0, 393.0),
                    vec2(320.0, 568.0),
                    vec2(1024.0, 1366.0),
                    vec2(690.0, 830.0),
                ][self.noise.below(5)];
                self.say(format!("screen {:?}", self.size));
                self.passes(2);
            }
            90 => {
                self.say("window hidden for a while".into());
                for _ in 0..3 {
                    self.pass_seen(Vec::new(), false);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            91..=93 => self.outside(),
            94 if self.noise.below(5) == 0 => self.restart(),
            95 => {
                self.say("a second passes".into());
                self.time += 1.0;
                std::thread::sleep(Duration::from_millis(30));
                self.passes(2);
            }
            _ => self.passes(3),
        }
    }

    /// Something happens elsewhere: files come and go, the song goes on.
    fn outside(&mut self) {
        let music = self.root.join("music");
        let library = self.app().core.library.clone();
        let tracks = library.snapshot().tracks.clone();
        let some: Vec<TrackId> = (0..1 + self.noise.below(3))
            .filter_map(|_| tracks.get(self.noise.below(tracks.len())).map(|t| t.id))
            .collect();
        match self.noise.below(8) {
            0 => {
                // (What was renamed for the mood is where it was again.)
                let _ = std::fs::rename(music.join("D"), music.join("B"));
                let gone = music.join("A/02.flac");
                self.say("a file goes".into());
                let _ = std::fs::remove_file(gone);
            }
            1 => {
                self.say("a file comes back".into());
                make_files(&self.root);
            }
            2 => {
                self.say("a folder is moved away".into());
                let _ = std::fs::rename(music.join("B"), self.root.join("B away"));
            }
            3 => {
                self.say("a folder is moved back".into());
                let _ = std::fs::rename(self.root.join("B away"), music.join("B"));
            }
            4 => {
                self.say(format!("songs {some:?} are removed"));
                let _ = library.remove_tracks(&some);
            }
            5 => {
                self.say("a song is retagged".into());
                write_flac(
                    &music.join("A/03.flac"),
                    "gap_b.flac",
                    &[("TITLE", "Another"), ("ALBUM", "Second"), ("ARTIST", "Who")],
                );
            }
            6 => {
                self.say("songs are played by something else".into());
                self.app().core.player.send(Command::PlayTracks {
                    tracks: some,
                    start_index: 0,
                });
            }
            _ => {
                self.say(format!("stars for {some:?}"));
                let _ = library.set_rating(&some, 4);
            }
        }
        library.rescan();
        self.passes(2);
    }

    /// The app is quit and started again: what it kept is what it had.
    fn restart(&mut self) {
        self.say("quit and start".into());
        self.settle();
        let (mut settings, library) = {
            let app = self.app();
            (app.settings.clone(), app.core.library.clone())
        };
        // (Kept where they belong when they are written: the sound in force with its
        // device, two pinned albums that have become one as one pin.)
        settings.keep_sound();
        restate_pins(&mut settings.pinned, Pin::clone);
        self.app().shutdown();
        // (After the player's last word: a play that was going on is counted then.)
        let mut songs = summary(&library);
        drop(library);
        self.app = None;
        self.device = None;
        self.start();
        let app = self.app.as_mut().expect("the app runs");
        let mut now = app.settings.clone();
        // (The language is the test's choice, the window's size the system's.)
        now.window_size = settings.window_size;
        if now != settings {
            let what = format!("other settings after a start: {settings:#?}\nnow {now:#?}");
            self.fail(&what);
        }
        let library = self.app().core.library.clone();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        let after = summary(&library);
        // (A song whose file is gone and of which the listener kept nothing leaves the
        // library with the first scan that is sure the file is gone.)
        songs.retain(|song| !song.ends_with(NOTHING_KEPT) || after.contains(song));
        if after != songs {
            let differs: Vec<String> = songs
                .iter()
                .zip(&after)
                .filter(|(a, b)| a != b)
                .take(5)
                .map(|(a, b)| format!("{a}\n   now {b}"))
                .collect();
            self.fail(&format!(
                "another library after a start ({} and {} lines): {differs:#?}",
                songs.len(),
                after.len()
            ));
        }
    }

    /// Lets everything that was started finish, and the screen come to rest.
    fn settle(&mut self) {
        self.pass(vec![Event::PointerGone]);
        self.app().core.player.send(Command::Pause);
        let library = self.app().core.library.clone();
        library.cancel_loudness();
        library.cancel_check();
        for _ in 0..3 {
            library.wait_for_scan(Duration::from_secs(30));
            self.passes(2);
            // The edits that were asked for are through when this one is.
            let (done, edited) = channel();
            self.app().edits.run(move || {
                let _ = done.send(());
            });
            edited
                .recv_timeout(Duration::from_secs(20))
                .expect("the edits come to an end");
            self.passes(2);
        }
        // Left alone, it is drawn a few times more (an animation, a cover that
        // arrives), and then only when there is something to show.
        let (began, mut paused) = (Instant::now(), false);
        let until = began + Duration::from_secs(12);
        let mut quiet = 0;
        while quiet < 5 {
            // (A folder of a server that was to be played may have been read only now.)
            if !paused && began.elapsed() > Duration::from_secs(3) {
                self.app().core.player.send(Command::Pause);
                paused = true;
            }
            self.pass(Vec::new());
            // (An open menu is looked at ten times a second: `MENU_LOOK_AGAIN`.)
            if self.repaint >= MENU_LOOK_AGAIN {
                quiet += 1;
            } else {
                quiet = 0;
            }
            if Instant::now() > until {
                let causes = self.ctx.repaint_causes();
                let app = self.app();
                let what = format!(
                    "the screen never comes to rest: {:?} {:?}, asked again by {causes:?}",
                    app.nav, app.player.state
                );
                self.fail(&what);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// An action by its name (it may hold hundreds of songs).
fn told(action: &Action) -> String {
    let (name, about) = match action {
        Action::PlayTracks(..) => ("play", String::new()),
        Action::PlaySimilar(id) => ("play similar songs", format!("{id}")),
        Action::PlayNext(ids) => ("play next", format!("{ids:?}")),
        Action::Enqueue(ids) => ("add to the queue", format!("{ids:?}")),
        Action::AddToPlaylist(list, ids) => ("add to playlist", format!("{list} {ids:?}")),
        Action::NewPlaylistWith(ids) => ("a new playlist with", format!("{ids:?}")),
        Action::SetFavorite(ids, on) => ("favourites", format!("{ids:?} {on}")),
        Action::SetRating(ids, stars) => ("stars", format!("{ids:?} {stars}")),
        Action::ShowInfo(id) => ("song info", format!("{id}")),
        Action::RemoveFromPlaylist(list, items) => {
            ("remove from playlist", format!("{list} {items:?}"))
        }
        Action::MovePlaylistItems(list, items, to) => {
            ("move in playlist", format!("{list} {items:?} to {to}"))
        }
        Action::RemoveFromLibrary(ids) => ("remove from the library", format!("{ids:?}")),
        Action::Go(nav) => ("go to", format!("{nav:?}")),
        Action::RenameSmart(name) => ("rename smart playlist", name.clone()),
        Action::DeleteSmart(name) => ("delete smart playlist", name.clone()),
        Action::EditSmart(name) => ("edit smart playlist", name.clone()),
        Action::ShowDuplicates(id) => ("duplicates of", format!("{id:?}")),
        Action::CorrectSongs(ids) => ("correct", format!("{ids:?}")),
        Action::TogglePin(pin) => ("pin", format!("{pin:?}")),
        _ => ("something else", String::new()),
    };
    format!("{name} {about}")
}

/// A line of text on the screen.
struct Line {
    /// Where its letters are, as far as they are seen.
    at: Rect,
    words: String,
    /// Something as low as a button that covers a part of it.
    under: Option<Rect>,
}

/// The lines of text a shape draws on those that are there: what it covers is gone.
fn lay_out(lines: &mut Vec<Line>, shape: &egui::Shape, seen: Rect) {
    match shape {
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| lay_out(lines, s, seen)),
        egui::Shape::Rect(rect) if rect.fill.a() == 255 => {
            let over = rect.rect.intersect(seen);
            lines.retain_mut(|Line { at, under, .. }| {
                if !over.y_range().contains(at.center().y) || !over.intersects(*at) {
                    return true;
                }
                // (Of a line that is covered in part, the longer end that is left.)
                let (left, right) = (over.left() - at.left(), at.right() - over.right());
                if left >= right {
                    at.max.x = at.max.x.min(over.left());
                } else {
                    at.min.x = at.min.x.max(over.right());
                }
                if rect.rect.height() < 50.0 {
                    *under = Some(over);
                }
                at.width() > 3.0
            });
        }
        egui::Shape::Text(text) => {
            for row in &text.galley.rows {
                // (Where its letters are: a line that goes on after something else
                // begins with the room of that.)
                let mut letters = row.glyphs.iter().filter(|g| !g.chr.is_whitespace());
                let Some(first) = letters.next() else {
                    continue;
                };
                let last = letters.next_back().unwrap_or(first);
                let from = text.pos + row.pos.to_vec2();
                let across = (from.x + first.pos.x)..=(from.x + last.max_x());
                let down = row.rect().translate(text.pos.to_vec2()).y_range();
                let at = Rect::from_x_y_ranges(across, down);
                // (A line is higher than its letters.)
                let at = at.shrink2(vec2(0.0, at.height() * 0.25)).intersect(seen);
                if at.width() > 3.0 && at.height() > 3.0 {
                    lines.push(Line {
                        at,
                        words: row.text().trim().to_string(),
                        under: None,
                    });
                }
            }
        }
        _ => {}
    }
}

/// What the library holds, line by line.
fn summary(library: &Library) -> Vec<String> {
    let snapshot = library.snapshot();
    let mut lines: Vec<String> = snapshot
        .tracks
        .iter()
        .map(|t| {
            format!(
                "{} {:?} {:?} {:?} {:?} {:?} ♥{} ★{} plays {} there {}",
                t.id,
                t.title,
                t.artist,
                t.album,
                t.album_artist,
                t.genre,
                t.favorite,
                t.rating,
                t.play_count,
                t.available
            )
        })
        .collect();
    lines.sort();
    for playlist in library.playlists() {
        let items: Vec<TrackId> = library
            .playlist_items(playlist.id)
            .iter()
            .map(|item| item.track_id)
            .collect();
        lines.push(format!("list {:?} {items:?}", playlist.name));
    }
    lines
}

/// How the line of a song ends whose file is gone and that means nothing to anybody.
const NOTHING_KEPT: &str = "♥false ★0 plays 0 there false";

/// What is typed. (Nothing in it is an address: a test asks nobody's network.)
const WORDS: [&str; 14] = [
    "a",
    "ㄱㄴ",
    "재즈",
    "음악 목록",
    "year : 1999-2005",
    "artist:who title:\"one\"",
    "genre:재즈 rating:>=3",
    "🎧 e\u{301}",
    "\u{202e}abc \u{0}",
    "x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x x",
    "-1",
    "99999999999999999999",
    "not favorite: missing:",
    " ",
];

/// A FLAC file: the sound of the fixture `of` under these tags.
fn write_flac(path: &Path, of: &str, tags: &[(&str, &str)]) {
    let fixture = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")).join(of);
    let good = std::fs::read(fixture).unwrap();
    // "fLaC", then the blocks: the type (and whether it is the last) and the length.
    let (mut at, mut info) = (4, Vec::new());
    loop {
        let (head, len) = (
            good[at],
            u32::from_be_bytes([0, good[at + 1], good[at + 2], good[at + 3]]) as usize,
        );
        if head & 0x7F == 0 {
            info = good[at + 4..at + 4 + len].to_vec();
        }
        at += 4 + len;
        if head & 0x80 != 0 {
            break;
        }
    }
    let mut comments = Vec::new();
    comments.extend_from_slice(&4u32.to_le_bytes());
    comments.extend_from_slice(b"test");
    comments.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for (key, value) in tags {
        let line = format!("{key}={value}");
        comments.extend_from_slice(&(line.len() as u32).to_le_bytes());
        comments.extend_from_slice(line.as_bytes());
    }
    let mut out = b"fLaC".to_vec();
    out.extend_from_slice(&(info.len() as u32).to_be_bytes());
    out.extend_from_slice(&info);
    let len = (comments.len() as u32).to_be_bytes();
    out.extend_from_slice(&[0x84, len[1], len[2], len[3]]);
    out.extend_from_slice(&comments);
    out.extend_from_slice(&good[at..]);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, out).unwrap();
}

/// A quiet WAV file of so many seconds.
fn write_wav(path: &Path, seconds: u32) {
    let rate = 8_000u32;
    let data: Vec<u8> = (0..rate * seconds)
        .flat_map(|n| ((((n % 40) as i16) - 20) * 100).to_le_bytes())
        .collect();
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, wav).unwrap();
}

/// The music and the other files of the test, those of them that are not there.
fn make_files(root: &Path) {
    let music = root.join("music");
    let make = |path: PathBuf, write: &dyn Fn(&Path)| {
        if !path.exists() {
            write(&path);
        }
    };
    for (n, title) in ["One", "Two (feat. Guest)", "Three - Live", "넷", ""]
        .into_iter()
        .enumerate()
    {
        make(music.join(format!("A/{:02}.flac", n + 1)), &|path| {
            let number = (n + 1).to_string();
            write_flac(
                path,
                ["gap_a.flac", "gap_b.flac"][n % 2],
                &[
                    ("TITLE", title),
                    ("ARTIST", "Who"),
                    ("ARTIST", "Whom & Co; Others"),
                    ("ALBUM", "First 첫 앨범"),
                    ("ALBUMARTIST", if n == 4 { "" } else { "Who" }),
                    ("COMPOSER", "Bach, J. S."),
                    ("CONDUCTOR", "Someone"),
                    ("GENRE", ["재즈", "Rock; Pop"][n % 2]),
                    ("DATE", "1999-05"),
                    ("TRACKNUMBER", &number),
                    ("DISCNUMBER", ["1", "2"][n / 3]),
                    (
                        "LYRICS",
                        "[00:00.10]a line\n[00:00.50]두 번째 줄\n[00:00.80]the last",
                    ),
                    ("REPLAYGAIN_TRACK_GAIN", "-6.5 dB"),
                ],
            );
        });
    }
    // The same songs once more, one of them another version.
    make(music.join("B/one again.flac"), &|path| {
        write_flac(path, "gap_a.flac", &[("TITLE", "One"), ("ARTIST", "Who")]);
    });
    make(music.join("B/one live.flac"), &|path| {
        write_flac(
            path,
            "gap_b.flac",
            &[
                ("TITLE", "One (Live)"),
                ("ARTIST", "Who"),
                ("ALBUM", "둘째"),
            ],
        );
    });
    make(
        music.join("B/긴 이름의 노래 ".to_string() + &"아주 ".repeat(20) + ".wav"),
        &|path| {
            write_wav(path, 9);
        },
    );
    // A record in one file, with its sheet.
    make(music.join("C/record.wav"), &|path| write_wav(path, 6));
    make(music.join("C/record.cue"), &|path| {
        std::fs::write(
            path,
            "PERFORMER \"Who\"\nTITLE \"Record\"\nFILE \"record.wav\" WAVE\n\
             TRACK 01 AUDIO\nTITLE \"Side A\"\nINDEX 01 00:00:00\n\
             TRACK 02 AUDIO\nTITLE \"Side B\"\nINDEX 01 00:03:10\n",
        )
        .unwrap();
    });
    make(music.join("C/broken.mp3"), &|path| {
        std::fs::write(path, [0x55u8; 5000]).unwrap();
    });
    make(root.join("more/loose.wav"), &|path| write_wav(path, 2));
    std::fs::create_dir_all(root.join("saved")).unwrap();
    std::fs::create_dir_all(root.join("files")).unwrap();
    make(root.join("files/songs.m3u8"), &|path| {
        std::fs::write(path, "#EXTM3U\n../music/A/01.flac\n../music/none.flac\n").unwrap();
    });
    make(root.join("files/phones.txt"), &|path| {
        std::fs::write(
            path,
            "Preamp: -6 dB\nFilter 1: ON PK Fc 105 Hz Gain 6 dB Q 0.7\n",
        )
        .unwrap();
    });
    make(root.join("files/room.wav"), &|path| write_wav(path, 1));
    make(root.join("files/Library.xml"), &|path| {
        std::fs::write(path, "<?xml version=\"1.0\"?><plist><dict/></plist>").unwrap();
    });
    make(root.join("files/data.json"), &|path| {
        std::fs::write(path, "{}").unwrap();
    });
}

/// A media server with a few songs, one of them of a kind the app cannot play.
fn media_server() -> net_support::FakeServer {
    let song = |title: &str| {
        let sound = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/gap_a.flac"
        ))
        .unwrap();
        net_support::Track::new(title, "audio/flac", sound)
            .artist("Who")
            .album("Far")
            .duration_ms(1000)
    };
    net_support::FakeServer::start(vec![
        net_support::folder(
            "음악",
            vec![
                net_support::Node::Track(song("One")),
                net_support::Node::Track(song("둘")),
                net_support::folder("Empty", Vec::new()),
            ],
        ),
        net_support::Node::Track(net_support::Track::new(
            "Broken",
            "audio/mpeg",
            vec![0x55; 3000],
        )),
    ])
}

/// A network folder (WebDAV) with a song and a folder.
fn file_server() -> net_support::HttpServer {
    let sound = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/gap_b.flac"
    ))
    .unwrap();
    net_support::HttpServer::start(move |request| {
        let entry = |href: &str, folder: bool| {
            format!(
                "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{}</D:prop>\
                 <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                if folder {
                    "<D:resourcetype><D:collection/></D:resourcetype>".to_string()
                } else {
                    format!(
                        "<D:resourcetype/><D:getcontentlength>{}</D:getcontentlength>",
                        sound.len()
                    )
                }
            )
        };
        let list = |entries: String| {
            net_support::Reply::Bytes(net_support::response(
                207,
                "Multi-Status",
                &[("Content-Type", "application/xml")],
                format!(
                    "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">{entries}</D:multistatus>"
                )
                .as_bytes(),
            ))
        };
        match (request.method.as_str(), request.path.as_str()) {
            ("PROPFIND", "/dav/") => list(
                [
                    entry("/dav/", true),
                    entry("/dav/in/", true),
                    entry("/dav/song.flac", false),
                ]
                .concat(),
            ),
            ("PROPFIND", "/dav/in/") => {
                list([entry("/dav/in/", true), entry("/dav/in/a.flac", false)].concat())
            }
            ("GET", path) if path.ends_with(".flac") => net_support::Reply::Bytes(
                net_support::response(200, "OK", &[("Content-Type", "audio/flac")], &sound),
            ),
            _ => net_support::Reply::Bytes(net_support::response(404, "Not Found", &[], b"")),
        }
    })
}

fn run(seed: u64, phone: bool, steps: usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut monkey = Monkey::new(seed, phone, &root);
    let library = monkey.app().core.library.clone();
    library.add_folder(&root.join("music")).unwrap();
    assert!(library.wait_for_scan(Duration::from_secs(30)));
    assert_eq!(library.snapshot().tracks.len(), 10);
    monkey.passes(3);
    for _ in 0..steps {
        monkey.step();
    }
    monkey.settle();
    monkey.restart();
    monkey.settle();
    eprintln!(
        "seed {seed}{}: {} passes, the slowest {:?}",
        if phone { " (phone)" } else { "" },
        monkey.passes,
        monkey.slowest
    );
}

fn seeds() -> std::ops::RangeInclusive<u64> {
    let asked = std::env::var("ONEUM_MONKEY_SEEDS").unwrap_or_default();
    let mut ends = asked.split('-').filter_map(|n| n.parse().ok());
    let first = ends.next().unwrap_or(1);
    first..=ends.next().unwrap_or(first)
}

fn steps() -> usize {
    std::env::var("ONEUM_MONKEY_STEPS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(400)
}

/// The app over the test's music, for a test of one thing.
fn at_rest(phone: bool) -> (tempfile::TempDir, Monkey) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut monkey = Monkey::new(1, phone, &root);
    let library = monkey.app().core.library.clone();
    library.add_folder(&root.join("music")).unwrap();
    assert!(library.wait_for_scan(Duration::from_secs(30)));
    monkey.settle();
    (dir, monkey)
}

/// The system's sound service may take seconds to say which outputs there are: the
/// window does not stand still for it, and asks once.
#[test]
fn a_slow_answer_about_the_outputs_holds_nothing_up() {
    let (_dir, mut monkey) = at_rest(false);
    let app = monkey.app();
    app.devices_checked = None;
    let (answer, awaited) = channel::<()>();
    let began = Instant::now();
    app.refresh_devices_from(move || {
        let _ = awaited.recv_timeout(Duration::from_secs(20));
        vec![OutputDeviceInfo {
            id: "it".into(),
            name: "It".into(),
            is_default: true,
        }]
    });
    assert!(began.elapsed() < Duration::from_secs(5));
    // Asked again before it has answered, the system is left alone.
    app.devices_checked = None;
    app.refresh_devices_from(|| panic!("asked twice"));
    monkey.passes(3);
    assert!(monkey.app().devices.is_none(), "nothing is known yet");
    answer.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while monkey.app().devices.is_none() {
        assert!(Instant::now() < until, "the answer comes in");
        monkey.passes(1);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(monkey.app().devices.as_ref().unwrap()[0].name, "It");
    assert!(!monkey.app().devices_asked);
}

/// The larger everything is made with ⌘ +, the more room it needs: the window grows with
/// it where it has to, and cannot be made smaller than that. (Left as it was, its buttons
/// lay on one another and ended beyond its edge.)
#[test]
fn the_window_has_room_for_what_is_zoomed_in() {
    let (_dir, mut monkey) = at_rest(false);
    monkey.size = vec2(1180.0, 760.0);
    monkey.passes(2);
    monkey.ctx.set_zoom_factor(1.2);
    monkey.passes(4);
    assert_eq!(monkey.size, vec2(1180.0, 760.0), "there is room enough");
    assert_eq!(monkey.least, vec2(760.0, 480.0) * 1.2);
    monkey.ctx.set_zoom_factor(1.75);
    monkey.passes(4);
    assert_eq!(monkey.size, vec2(1330.0, 840.0));
    // The mini player has a size of its own, zoomed as well; and back.
    monkey.app().mini_toggle = true;
    monkey.passes(3);
    let mini = vec2(MINI_WIDTH, theme::PLAYER_BAR_HEIGHT);
    assert_eq!(monkey.size, mini * 1.75);
    monkey.ctx.set_zoom_factor(2.0);
    monkey.passes(4);
    assert_eq!(monkey.size, mini * 2.0);
    monkey.ctx.set_zoom_factor(1.0);
    monkey.passes(4);
    assert_eq!((monkey.least, monkey.size), (mini, mini));
    monkey.app().mini_toggle = true;
    monkey.passes(4);
    assert_eq!(monkey.size, vec2(1330.0, 840.0), "as large as it was");
    assert_eq!(monkey.least, vec2(760.0, 480.0));
}

/// A window that is open when the screen becomes another one (a phone that is turned, an
/// app beside it) is put in the middle of it by the size it had: it is drawn once more
/// at once, and does not stay beyond the edge until something happens.
#[test]
fn an_open_window_is_in_place_when_the_screen_has_changed() {
    let (_dir, mut monkey) = at_rest(true);
    monkey.size = vec2(690.0, 830.0);
    monkey.app().phone_request(UiRequest::NewSmartPlaylist);
    monkey.settle();
    monkey.size = vec2(320.0, 568.0);
    // (Each pass that is not followed by another at once is looked at.)
    for _ in 0..4 {
        monkey.pass(Vec::new());
        monkey.look_at_places();
        if monkey.repaint > Duration::from_millis(400) {
            break;
        }
    }
    let field = |c: &&Control| c.role == Role::TextInput;
    let field = monkey.controls.iter().find(field).expect("its fields").at;
    assert!((field.center().x - 160.0).abs() < 60.0, "{field:?}");
}

/// The page of an album shows songs of it in the smallest window too, with the meters
/// on and as high as they can be made, and with a panel beside it: also where the menus
/// are in the window, and with letters whose lines are as high as those of Windows (a
/// third higher than the letters are; on a Mac it is a sixth).
#[test]
fn an_album_shows_its_songs_in_a_low_window() {
    let (_dir, mut monkey) = at_rest(false);
    monkey.size = LEAST_WINDOW.into();
    monkey.app().settings.show_meter = true;
    let snapshot = monkey.app().snapshot.clone();
    let album = (snapshot.albums().iter())
        .max_by_key(|album| album.tracks.len())
        .expect("an album");
    let titles: Vec<String> = (album.tracks.iter())
        .map(|&at| snapshot.tracks[at as usize].title.to_string())
        .collect();
    assert!(titles.len() > 1, "{titles:?}");
    for high in [false, true] {
        if high {
            monkey.raise_lines(1.33);
        }
        for menu in [false, true] {
            monkey.app().window_menu = menu;
            // (Beside a panel the buttons take two lines.)
            for (panel, least) in [(RightPanel::Hidden, 2), (RightPanel::Queue, 1)] {
                monkey.app().settings.right_panel = panel;
                monkey.app().go(Nav::Album(album.key));
                monkey.settle();
                let rows = (monkey.whole.iter())
                    .filter(|words| titles.contains(words))
                    .count();
                assert!(
                    rows >= least,
                    "{rows} of {titles:?}, {panel:?}, menu {menu}, high {high}"
                );
            }
        }
    }
}

/// The page of an album is that of the corrected one from the moment the library shows
/// it, however long the word that the songs were corrected takes: a picture made in
/// between has no album to show under the old key, and led to the list of all albums,
/// Back forgotten. The same when it is taken back; and a word that comes before the
/// next look at the library finds the page's album there.
#[test]
fn an_albums_page_stays_open_while_its_songs_are_corrected() {
    for phone in [false, true] {
        let (_dir, mut monkey) = at_rest(phone);
        let library = monkey.app().core.library.clone();
        let snapshot = library.snapshot();
        let old = snapshot.albums()[0].key;
        let songs: Vec<TrackId> = (snapshot.albums()[0].tracks.iter())
            .map(|&at| snapshot.tracks[at as usize].id)
            .collect();
        let named = |name: &str| crate::library::correct::Change {
            album: crate::library::correct::FieldChange::Set(name.into()),
            ..Default::default()
        };
        monkey.app().settings.pinned = vec![Pin::Album(old)];
        monkey.app().go(Nav::Album(old));
        monkey.settle();
        let page = |monkey: &mut Monkey| {
            let app = monkey.app();
            let Nav::Album(open) = app.nav else {
                panic!("phone {phone}: {:?} is open", app.nav);
            };
            if phone {
                assert!(app.phone.shows(&Nav::Album(open)), "its page");
            }
            assert!(app.snapshot.album_index(open).is_some(), "an album");
            open
        };

        let done = library.correct(&songs, &named("Right")).unwrap();
        let now = done.album_key.unwrap();
        assert_ne!(old, now);
        monkey.passes(2);
        assert_eq!(page(&mut monkey), now);
        monkey.app().corrected(done);
        assert_eq!(monkey.app().settings.pinned, [Pin::Album(now)]);
        let Some(ToastAction::UndoCorrection(done)) = (monkey.app().toast.take())
            .and_then(|toast| toast.action)
            .map(|(_, action)| action)
        else {
            panic!("a way back");
        };
        let changed = library.restore_corrections(&done.corrected).unwrap();
        monkey.passes(2);
        assert_eq!(page(&mut monkey), old);
        monkey.app().correction_undone(done, Ok(changed));
        assert_eq!(monkey.app().settings.pinned, [Pin::Album(old)]);

        let done = library.correct(&songs, &named("Other")).unwrap();
        let other = done.album_key.unwrap();
        monkey.app().corrected(done);
        assert_eq!(page(&mut monkey), other);
    }
}

/// The two buttons of a question are inside it on every phone, in either language.
#[test]
fn the_buttons_of_a_question_are_inside_it() {
    for lang in [Lang::Ko, Lang::En] {
        let (_dir, mut monkey) = at_rest(true);
        monkey.app().lang = lang;
        let song = monkey.app().snapshot.tracks[0].id;
        let s = lang.strings();
        for width in [320.0, 360.0, 375.0, 393.0, 440.0] {
            monkey.size = vec2(width, 700.0);
            let removes = Dialog::RemoveTracks {
                tracks: vec![song],
                own_copies: true,
            };
            let keeps = Dialog::Keep(crate::ui::keep::Found {
                name: "Abbey Road".into(),
                place: "/kept/nas/Abbey Road".into(),
                plan: crate::app::keep::Plan {
                    songs: 17,
                    bytes: 400 << 20,
                    unread: 1,
                    ..Default::default()
                },
                room: Some(0),
            });
            let deletes = Dialog::DeleteKept {
                name: "Abbey Road".into(),
                place: "/kept/nas/Abbey Road".into(),
            };
            for (dialog, goes_on) in [
                (keeps, s.keep_yes),
                (deletes, s.delete),
                (removes, s.remove_from_library),
                (Dialog::RemoveFolder(1, "/music".into()), s.remove_folder),
                (Dialog::DeletePlaylist(1, "Late".into()), s.delete),
                (Dialog::new_playlist("Late", vec![song]), s.ok),
            ] {
                monkey.app().dialog = Some(dialog);
                monkey.settle();
                for name in [goes_on, s.cancel] {
                    let named = |c: &&Control| c.role == Role::Button && c.label == name;
                    let at = monkey.controls.iter().find(named).expect(name).at;
                    let inside = at.left() > 27.0 && at.right() < width - 27.0;
                    assert!(inside, "{name:?} {at:?} in {width}");
                    assert!(at.height() > 44.0, "high enough for a finger: {at:?}");
                }
            }
        }
    }
}

/// The words at the top of the queue have room beside its buttons in either language,
/// however many songs there are and however narrow the panel is made.
#[test]
fn the_queue_says_how_many_songs_there_are_beside_its_buttons() {
    for (lang, times) in [(Lang::En, 1), (Lang::En, 700), (Lang::Ko, 700)] {
        let (_dir, mut monkey) = at_rest(false);
        monkey.app().settings.right_panel = RightPanel::Queue;
        monkey.app().lang = lang;
        let song = monkey.app().snapshot.tracks[0].id;
        monkey.app().core.player.send(Command::PlayTracks {
            tracks: vec![song; times],
            start_index: 0,
        });
        let until = Instant::now() + Duration::from_secs(10);
        while monkey.app().player.queue.len() != times {
            assert!(Instant::now() < until, "the queue is there");
            monkey.pass(Vec::new());
            std::thread::sleep(Duration::from_millis(2));
        }
        monkey.settle();
        let edge = pos2(monkey.size.x - 300.0, 400.0);
        monkey.drag(edge, edge + vec2(150.0, 0.0), 6, true);
        monkey.settle();
        let buttons = [lang.strings().queue_save, lang.strings().clear_queue];
        for name in buttons {
            assert!(monkey.controls.iter().any(|c| c.label == name), "{name}");
        }
    }
}

/// The search opened while a page slides in on its tab, and a playlist deleted while its
/// page does: the first page of the tab is not drawn over itself (`read` finds that by
/// what egui writes about it).
#[test]
fn a_page_that_goes_while_it_slides_in_leaves_no_second_first_page() {
    let (_dir, mut monkey) = at_rest(true);
    monkey.app().phone_request(UiRequest::Find);
    monkey.settle();
    monkey.app().go(Nav::Genres);
    monkey.passes(2);
    monkey.app().phone_request(UiRequest::Find);
    monkey.passes(3);

    let library = monkey.app().core.library.clone();
    let id = library.create_playlist("Going").unwrap();
    monkey.settle();
    monkey.app().go(Nav::Playlist(id));
    monkey.passes(2);
    library.delete_playlist(id).unwrap();
    monkey.app().playlists = library.playlists();
    monkey.passes(3);
}

#[test]
fn the_desk_survives_a_random_hand() {
    for seed in seeds() {
        run(seed, false, steps());
    }
}

#[test]
fn the_phone_survives_a_random_hand() {
    for seed in seeds() {
        run(seed, true, steps());
    }
}
