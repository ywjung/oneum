//! A touch the system takes away.
//!
//! A phone ends a finger's touch without it being lifted when the system takes over:
//! the swipe home or to another app, a call, Control Center, the notifications. Each
//! touch the app was following is then cancelled. For the touch that stands for the
//! pointer, `egui-winit` sends only "the pointer is gone", and egui keeps its button
//! pressed: on purpose, because a mouse that leaves the window while it drags a slider
//! must not end the drag. So whatever that finger held stays held. A slider stays
//! dragged until the next touch, wherever it lands, and is then set to where that touch
//! is: the app's volume, held when the app was left, went to the place of the first tap
//! after coming back (near the right end: nearly full). A row carried in a list went
//! there too, and the seek bar sent the song there.
//!
//! Here the touch is let go of as it was cancelled: the press ends where the finger
//! last was (a slider keeps the value the finger gave it), and not as a tap: a touch
//! the system took is no tap of the listener's, so nothing under it is pressed. egui
//! counts a press as no tap once the pointer moved farther than a tap allows; it is
//! told so with one move out there before the release. egui reads the moves of a frame
//! only for that and for where the pointer ends up, which is the release's place: no
//! widget is shown the place out there, and no speed is made of it.
//!
//! What else it takes care of:
//! - The release ends its pass. A widget whose drag ends is given the place the pointer
//!   has at the end of the pass: a touch that comes after it in the same input would
//!   set the slider to its own place after all. So what comes after the release waits
//!   for the next pass.
//! - The app is told that a taken touch was let go of in this pass ([`LetGo::taken`]):
//!   what the finger was in the middle of and that is done when it lets go (pulling a
//!   page back or the player down, carrying a row, seeking) is given up, not done.
//! - A pass that showed nothing (the window hidden) is given by eframe to the next one
//!   again, before the new input ([`GivenAgain`]). That part was gone through already,
//!   and is not gone through twice (it would let go of the same touch again). When a
//!   release put in it has not been through egui yet, the pointer input after it waits
//!   until it has: the release ends the pass egui goes through.
//! - When the end of the followed finger never reached here (Android lets the input of
//!   a window go with the window, a verification script takes the real fingers out
//!   while it runs), the next finger `egui-winit` makes the pointer is followed anew,
//!   and a press of the lost one that egui still holds is let go of first, as above.
use eframe::egui::{Event, Modifiers, PointerButton, Pos2, TouchId, TouchPhase, Vec2};

/// The touch that stands for the pointer, as `egui-winit` chooses it: the first finger
/// down while no other is followed.
#[derive(Debug, Clone, Copy)]
struct Followed {
    id: TouchId,
    /// Where it went down: where a tap would have to stay near.
    origin: Pos2,
    /// Where the pointer is now.
    at: Pos2,
    /// Its press reached egui (and was not let go of since).
    pressed: bool,
}

impl Followed {
    /// The events that let go of its press where it is, as no tap (see the module).
    fn release(&self, max_click_dist: f32) -> [Event; 3] {
        let far = self.origin + Vec2::splat(max_click_dist.max(0.0) + 1.0);
        [
            Event::PointerMoved(far),
            Event::PointerButton {
                pos: self.at,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            },
            Event::PointerGone,
        ]
    }
}

/// How many events [`Followed::release`] puts in.
const RELEASE_LEN: usize = 3;

/// What [`TouchCancels::let_go`] did to a pass's input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LetGo {
    /// A touch the system took is let go of in this pass: what it was in the middle of
    /// and that is done when a finger lets go is given up instead.
    pub taken: bool,
    /// Input waits for the next pass, which has to come soon.
    pub held: bool,
}

/// The input eframe gives a pass again. A pass that shows nothing (the window hidden,
/// or drawn late) runs the input hook and keeps the input as the hook left it for the
/// next pass, in front of that pass's own: the next hook sees it twice.
#[derive(Debug, Default)]
pub(super) struct GivenAgain {
    /// The input as the hook left it last time, and that pass's time.
    last: Vec<Event>,
    last_time: Option<f64>,
}

impl GivenAgain {
    /// How many of `events` (a pass's input, as eframe hands it to the hook) are the
    /// last pass's again. `shown_time` is the time of the last pass egui went through
    /// (its input's time): when that is the last pass's, egui took its input.
    pub(super) fn len(&self, events: &[Event], shown_time: f64) -> usize {
        let again =
            self.last_time.is_some_and(|last| last != shown_time) && events.starts_with(&self.last);
        if again { self.last.len() } else { 0 }
    }

    /// What the hook left in this pass's input (`events`, at `time`): the end of it.
    pub(super) fn remember(&mut self, events: &[Event], time: Option<f64>) {
        self.last.clear();
        self.last.extend_from_slice(events);
        self.last_time = time;
    }
}

#[derive(Debug, Default)]
pub(super) struct TouchCancels {
    followed: Option<Followed>,
    /// What came after a release that was put in: the next pass's.
    held: Vec<Event>,
    /// A taken touch was let go of in the last call's input.
    last_taken: bool,
}

impl TouchCancels {
    /// Ends the press of a cancelled touch in `events` (this pass's input, in order), as
    /// described in the module. The first `given_again` of them were gone through by the
    /// last call (see [`GivenAgain`]); `max_click_dist` is egui's: how far a tap may move.
    pub(super) fn let_go(
        &mut self,
        events: &mut Vec<Event>,
        given_again: usize,
        max_click_dist: f32,
    ) -> LetGo {
        let start = given_again.min(events.len());
        let taken = start > 0 && self.last_taken;
        if !self.held.is_empty() {
            events.splice(start..start, std::mem::take(&mut self.held));
        }
        if taken {
            // A release in the part given again has not been through egui yet: what of
            // the pointer comes after it waits, until egui has gone through the release.
            if let Some(next) = events[start..].iter().position(of_a_pointer) {
                self.held = events.split_off(start + next);
            }
            self.last_taken = true;
            return LetGo {
                taken,
                held: !self.held.is_empty(),
            };
        }
        let mut taken = false;
        let mut i = start;
        while i < events.len() {
            match &events[i] {
                Event::Touch { id, phase, pos, .. } => {
                    let (id, phase, pos) = (*id, *phase, *pos);
                    let followed = self.followed.filter(|f| f.id == id);
                    match phase {
                        TouchPhase::Start if self.followed.is_none() || made_pointer(events, i) => {
                            if let Some(lost) = self.followed.take().filter(|f| f.pressed) {
                                // The end of the finger before never came: its press
                                // is let go of first, and this finger waits.
                                events.splice(i..i, lost.release(max_click_dist));
                                self.held = events.split_off(i + RELEASE_LEN);
                                taken = true;
                                break;
                            }
                            self.followed = Some(Followed {
                                id,
                                origin: pos,
                                at: pos,
                                pressed: false,
                            });
                        }
                        TouchPhase::End if followed.is_some() => self.followed = None,
                        TouchPhase::Cancel if followed.is_some() => {
                            self.followed = None;
                            if let Some(f) = followed.filter(|f| f.pressed) {
                                let after = i + 1;
                                events.splice(after..after, f.release(max_click_dist));
                                // The pointer's own "gone" may stay; whatever else of
                                // the pointer comes after waits for the next pass.
                                let mut end = after + RELEASE_LEN;
                                while matches!(events.get(end), Some(Event::PointerGone)) {
                                    end += 1;
                                }
                                if let Some(next) = events[end..].iter().position(of_a_pointer) {
                                    self.held = events.split_off(end + next);
                                }
                                taken = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                Event::PointerMoved(pos) => {
                    if let Some(f) = self.followed.as_mut() {
                        f.at = *pos;
                    }
                }
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    ..
                } => {
                    if let Some(f) = self.followed.as_mut() {
                        f.at = *pos;
                        f.pressed = *pressed;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        self.last_taken = taken;
        LetGo {
            taken,
            held: !self.held.is_empty(),
        }
    }
}

/// `egui-winit` makes the finger that starts at `events[i]` the pointer: it sends the
/// pointer's move and press right after the touch (only for that finger).
fn made_pointer(events: &[Event], i: usize) -> bool {
    matches!(
        (events.get(i + 1), events.get(i + 2)),
        (
            Some(Event::PointerMoved(_)),
            Some(Event::PointerButton {
                button: PointerButton::Primary,
                pressed: true,
                ..
            })
        )
    )
}

/// An event of a pointer or a finger: one that tells egui where the pointer is.
fn of_a_pointer(event: &Event) -> bool {
    matches!(
        event,
        Event::PointerMoved(_)
            | Event::PointerButton { .. }
            | Event::Touch { .. }
            | Event::MouseWheel { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::{GivenAgain, LetGo, TouchCancels};
    use eframe::egui::{
        self, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Sense, TouchDeviceId,
        TouchId, TouchPhase, pos2, vec2,
    };

    /// What `egui-winit` sends for one finger (see its `on_touch`), for the touch that
    /// stands for the pointer.
    fn finger(id: u64, phase: TouchPhase, pos: Pos2) -> Vec<Event> {
        let touch = Event::Touch {
            device_id: TouchDeviceId(1),
            id: TouchId(id),
            phase,
            pos,
            force: None,
        };
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::default(),
        };
        match phase {
            TouchPhase::Start => vec![touch, Event::PointerMoved(pos), button(true)],
            TouchPhase::Move => vec![touch, Event::PointerMoved(pos)],
            TouchPhase::End => vec![touch, button(false), Event::PointerGone],
            TouchPhase::Cancel => vec![touch, Event::PointerGone],
        }
    }

    /// A phone's screen: a volume slider near its lower end and a button at the top.
    struct Screen {
        ctx: Context,
        cancels: TouchCancels,
        /// As `raw_input_hook` keeps it.
        again: GivenAgain,
        time: f64,
        volume: f32,
        clicks: usize,
        /// The input of passes that showed nothing, kept for the next one (as eframe
        /// keeps it while the window is hidden).
        pending: Vec<Event>,
        /// What `let_go` said of the last pass, and the input egui was given in it.
        said: LetGo,
        given: Vec<Event>,
    }

    const SLIDER_Y: f32 = 610.0;
    const BUTTON: Pos2 = pos2(50.0, 50.0);

    impl Screen {
        fn new() -> Self {
            let mut screen = Self {
                ctx: Context::default(),
                cancels: TouchCancels::default(),
                again: GivenAgain::default(),
                time: 0.0,
                volume: 0.2,
                clicks: 0,
                pending: Vec::new(),
                said: LetGo::default(),
                given: Vec::new(),
            };
            screen.frame(Vec::new());
            screen
        }

        /// The input of a pass 50 ms after the one before, as `raw_input_hook` leaves it.
        fn hooked(&mut self, new: Vec<Event>) -> Vec<Event> {
            let mut events = std::mem::take(&mut self.pending);
            events.extend(new);
            self.time += 0.05;
            let max_click_dist = self.ctx.options(|o| o.input_options.max_click_dist);
            let shown = self.ctx.input(|i| i.time);
            let given_again = self.again.len(&events, shown);
            self.said = self
                .cancels
                .let_go(&mut events, given_again, max_click_dist);
            self.again.remember(&events, Some(self.time));
            events
        }

        /// One pass with these events.
        fn frame(&mut self, new: Vec<Event>) {
            let events = self.hooked(new);
            self.given = events.clone();
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 800.0))),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let (volume, clicks) = (&mut self.volume, &mut self.clicks);
            let mut output = self.ctx.run_ui(input, |ui| {
                let button = ui.interact(
                    Rect::from_center_size(BUTTON, vec2(60.0, 40.0)),
                    ui.scope_id().with("button"),
                    Sense::click(),
                );
                if button.clicked() {
                    *clicks += 1;
                }
                ui.add_space(600.0);
                ui.spacing_mut().slider_width = 400.0;
                ui.add(egui::Slider::new(volume, 0.0..=1.0).show_value(false));
            });
            output.textures_delta.clear();
        }

        /// A pass that shows nothing (the window is hidden): eframe runs the hook and
        /// keeps the input for the next pass.
        fn hidden(&mut self, new: Vec<Event>) {
            self.pending = self.hooked(new);
        }

        /// A tap: down in one frame, up in the next.
        fn tap(&mut self, id: u64, at: Pos2) {
            self.frame(finger(id, TouchPhase::Start, at));
            self.frame(finger(id, TouchPhase::End, at));
            self.frame(Vec::new());
        }

        /// Holds the slider with a finger, a little way along it.
        fn hold_slider(&mut self, id: u64) -> f32 {
            let held = pos2(80.0, SLIDER_Y);
            self.frame(finger(id, TouchPhase::Start, held));
            self.frame(finger(id, TouchPhase::Move, held + vec2(2.0, 1.0)));
            let set = self.volume;
            assert!(
                (0.1..0.4).contains(&set),
                "the finger set the volume: {set}"
            );
            set
        }

        /// Releases egui was given in the last pass.
        fn releases(&self) -> usize {
            self.given
                .iter()
                .filter(|e| matches!(e, Event::PointerButton { pressed: false, .. }))
                .count()
        }
    }

    /// The volume is held when the system takes the touch (the swipe to another app):
    /// it stays where the finger put it, and the first tap after coming back, far from
    /// the slider, leaves it there. (Without the release the tap at the right of the
    /// screen set it to full.)
    #[test]
    fn a_slider_held_when_the_touch_is_taken_keeps_its_value() {
        let mut screen = Screen::new();
        let held = pos2(80.0, SLIDER_Y);
        screen.frame(finger(1, TouchPhase::Start, held));
        screen.frame(finger(1, TouchPhase::Move, held + vec2(2.0, 1.0)));
        let set = screen.volume;
        assert!(
            (0.1..0.4).contains(&set),
            "the finger set the volume: {set}"
        );
        screen.frame(finger(1, TouchPhase::Cancel, held + vec2(2.0, 1.0)));
        screen.frame(Vec::new());
        assert_eq!(screen.volume, set, "the cancel leaves the volume as it was");
        assert!(
            !screen.ctx.input(|i| i.pointer.any_down()),
            "nothing is held any more"
        );
        // Back in the app: a tap at the right end of the screen, nowhere near the slider.
        screen.tap(2, pos2(390.0, 300.0));
        assert_eq!(
            screen.volume, set,
            "a tap elsewhere does not move the volume"
        );
        // The slider still answers a finger of its own.
        screen.tap(3, pos2(200.0, SLIDER_Y));
        assert!(
            (screen.volume - 0.5).abs() < 0.05,
            "a tap on the slider sets it: {}",
            screen.volume
        );
    }

    /// A touch on a button that the system takes is no tap of it, however short; the
    /// next real tap is one, and only one.
    #[test]
    fn a_taken_touch_is_no_tap() {
        let mut screen = Screen::new();
        screen.frame(finger(1, TouchPhase::Start, BUTTON));
        screen.frame(finger(1, TouchPhase::Cancel, BUTTON));
        screen.frame(Vec::new());
        assert_eq!(
            screen.clicks, 0,
            "the cancelled touch did not press the button"
        );
        // Down and taken in the same frame: still no tap.
        let mut both = finger(2, TouchPhase::Start, BUTTON);
        both.extend(finger(2, TouchPhase::Cancel, BUTTON));
        screen.frame(both);
        screen.frame(Vec::new());
        assert_eq!(
            screen.clicks, 0,
            "nor one that went down and was taken at once"
        );
        screen.tap(3, BUTTON);
        assert_eq!(screen.clicks, 1, "a real tap presses it once");
        screen.tap(4, BUTTON + vec2(0.0, 300.0));
        assert_eq!(screen.clicks, 1, "a tap elsewhere does not");
    }

    /// Only the touch that stands for the pointer is let go of: a second finger that is
    /// taken leaves the first one's drag alone.
    #[test]
    fn a_second_finger_taken_leaves_the_first_alone() {
        let mut screen = Screen::new();
        let held = pos2(80.0, SLIDER_Y);
        screen.frame(finger(1, TouchPhase::Start, held));
        // A second finger: egui-winit sends only the touch for it.
        let mut events = finger(2, TouchPhase::Start, pos2(300.0, 200.0));
        events.truncate(1);
        screen.frame(events);
        let mut events = finger(2, TouchPhase::Cancel, pos2(300.0, 200.0));
        events.truncate(1);
        screen.frame(events);
        assert!(
            screen.ctx.input(|i| i.pointer.any_down()),
            "the first finger still holds the slider"
        );
        screen.frame(finger(1, TouchPhase::Move, pos2(200.0, SLIDER_Y)));
        assert!(
            (screen.volume - 0.5).abs() < 0.05,
            "and still moves it: {}",
            screen.volume
        );
        screen.frame(finger(1, TouchPhase::End, pos2(200.0, SLIDER_Y)));
        assert!(!screen.ctx.input(|i| i.pointer.any_down()));
    }

    /// Events without touches (a mouse) pass as they are.
    #[test]
    fn a_mouse_is_left_alone() {
        let mut cancels = TouchCancels::default();
        let mut events = vec![
            Event::PointerMoved(pos2(10.0, 10.0)),
            Event::PointerButton {
                pos: pos2(10.0, 10.0),
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::default(),
            },
            Event::PointerGone,
        ];
        let before = events.clone();
        let said = cancels.let_go(&mut events, 0, 6.0);
        assert_eq!(said, LetGo::default());
        assert_eq!(events, before);
    }

    /// The system takes the finger that holds the volume, and the next finger comes in
    /// the same input (a long frame, or a pass that showed nothing given again): the
    /// release ends its pass, and the next finger is the next pass's. (In one pass the
    /// slider was set to the next finger's place, as without the release.)
    #[test]
    fn a_taken_touch_and_the_next_one_in_one_pass() {
        let mut screen = Screen::new();
        let set = screen.hold_slider(1);
        let elsewhere = pos2(390.0, 300.0);
        let mut both = finger(1, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0));
        both.extend(finger(2, TouchPhase::Start, elsewhere));
        both.extend(finger(2, TouchPhase::End, elsewhere));
        screen.frame(both);
        assert!(screen.said.taken && screen.said.held, "{:?}", screen.said);
        assert_eq!(screen.volume, set, "the release keeps the volume");
        screen.frame(Vec::new());
        assert!(!screen.said.held);
        screen.frame(Vec::new());
        assert_eq!(
            screen.volume, set,
            "and the next finger, elsewhere, leaves it"
        );
        // A tap on the button right behind a taken touch is still that tap, once.
        let set = screen.hold_slider(3);
        let mut both = finger(3, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0));
        both.extend(finger(4, TouchPhase::Start, BUTTON));
        both.extend(finger(4, TouchPhase::End, BUTTON));
        screen.frame(both);
        screen.frame(Vec::new());
        screen.frame(Vec::new());
        assert_eq!(screen.volume, set);
        assert_eq!(screen.clicks, 1, "the tap after it presses the button");
    }

    /// The app is told in which pass a taken touch is let go of, and only then: also
    /// when the cancel came while the window showed nothing and reaches egui later.
    #[test]
    fn the_pass_of_a_taken_touch_is_told() {
        let mut screen = Screen::new();
        screen.frame(finger(1, TouchPhase::Start, BUTTON));
        assert!(!screen.said.taken);
        screen.frame(finger(1, TouchPhase::End, BUTTON));
        assert!(!screen.said.taken, "a finger lifted is no taken touch");
        screen.hold_slider(2);
        screen.frame(finger(2, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0)));
        assert!(screen.said.taken);
        screen.frame(Vec::new());
        assert!(!screen.said.taken, "only in its own pass");
        screen.hold_slider(3);
        screen.hidden(finger(3, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0)));
        screen.frame(Vec::new());
        assert!(screen.said.taken, "the pass egui goes through has it");
        screen.frame(Vec::new());
        assert!(!screen.said.taken);
    }

    /// eframe gives the input of passes that showed nothing to the next pass again,
    /// through the hook: a touch that went down and was taken while the window was
    /// hidden is let go of once, not again with every such pass.
    #[test]
    fn input_given_again_is_gone_through_once() {
        let mut screen = Screen::new();
        screen.hidden(finger(1, TouchPhase::Start, BUTTON));
        screen.hidden(finger(1, TouchPhase::Cancel, BUTTON));
        for _ in 0..4 {
            screen.hidden(Vec::new());
        }
        assert!(screen.pending.len() <= 8, "kept: {:?}", screen.pending);
        screen.frame(Vec::new());
        assert_eq!(screen.releases(), 1, "given: {:?}", screen.given);
        assert_eq!(screen.clicks, 0);
        assert!(!screen.ctx.input(|i| i.pointer.any_down()));
        screen.tap(2, BUTTON);
        assert_eq!(screen.clicks, 1);
    }

    /// The end of the followed finger never came (Android lets the input of a window go
    /// with the window; a verification script takes the real fingers out). The next
    /// finger that is made the pointer is followed anew, and the press egui still holds
    /// is let go of first: as no tap, and not as a move of the slider to the new finger.
    #[test]
    fn a_finger_whose_end_was_lost() {
        // The same id again (Android's first finger is always 0), a few points from
        // where the lost one went down: the cancel of the new one is no tap either.
        let mut screen = Screen::new();
        screen.frame(finger(0, TouchPhase::Start, pos2(43.0, 43.0)));
        screen.frame(finger(0, TouchPhase::Start, BUTTON));
        assert!(screen.said.taken && screen.said.held, "{:?}", screen.said);
        screen.frame(Vec::new());
        screen.frame(finger(0, TouchPhase::Cancel, BUTTON));
        screen.frame(Vec::new());
        assert_eq!(screen.clicks, 0, "neither press was a tap");
        assert!(!screen.ctx.input(|i| i.pointer.any_down()));
        screen.tap(0, BUTTON);
        assert_eq!(screen.clicks, 1, "the next tap is one");
        // Another id (an iPhone's): the slider the lost finger held keeps its value.
        let mut screen = Screen::new();
        let set = screen.hold_slider(0xAAA);
        let elsewhere = pos2(390.0, 300.0);
        screen.frame(finger(0xBBB, TouchPhase::Start, elsewhere));
        screen.frame(Vec::new());
        screen.frame(finger(0xBBB, TouchPhase::Cancel, elsewhere));
        screen.frame(Vec::new());
        screen.tap(0xCCC, elsewhere);
        assert_eq!(
            screen.volume, set,
            "the volume stays where the lost finger left it"
        );
    }

    /// The system takes the finger that holds the volume while the window shows nothing
    /// (the cancel is gone through in a pass egui does not see), and the next finger
    /// comes before egui has seen the release: the release still ends its pass. (The
    /// two in one pass set the slider to the next finger's place.)
    #[test]
    fn a_touch_taken_while_nothing_is_shown_and_the_next_one() {
        let elsewhere = pos2(390.0, 300.0);
        // Both in the input of the hidden pass.
        let mut screen = Screen::new();
        let set = screen.hold_slider(1);
        let mut both = finger(1, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0));
        both.extend(finger(2, TouchPhase::Start, elsewhere));
        both.extend(finger(2, TouchPhase::End, elsewhere));
        screen.hidden(both);
        screen.frame(Vec::new());
        assert!(screen.said.taken, "{:?}", screen.said);
        assert_eq!(screen.volume, set, "the release keeps the volume");
        screen.frame(Vec::new());
        screen.frame(Vec::new());
        assert_eq!(
            screen.volume, set,
            "and the next finger, elsewhere, leaves it"
        );
        // The cancel in the hidden pass, the next finger in the first pass shown.
        let mut screen = Screen::new();
        let set = screen.hold_slider(1);
        screen.hidden(finger(1, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0)));
        let mut tap = finger(2, TouchPhase::Start, elsewhere);
        tap.extend(finger(2, TouchPhase::End, elsewhere));
        screen.frame(tap);
        screen.frame(Vec::new());
        screen.frame(Vec::new());
        assert_eq!(screen.volume, set);
        assert!(!screen.ctx.input(|i| i.pointer.any_down()));
        // The lost finger's release, put in while hidden, and the new finger.
        let mut screen = Screen::new();
        let set = screen.hold_slider(0xAAA);
        screen.hidden(finger(0xBBB, TouchPhase::Start, elsewhere));
        screen.frame(finger(0xBBB, TouchPhase::End, elsewhere));
        screen.frame(Vec::new());
        screen.frame(Vec::new());
        assert_eq!(screen.volume, set);
        // A button tapped after a touch taken while hidden is still tapped, once.
        let mut screen = Screen::new();
        screen.hold_slider(1);
        screen.hidden(finger(1, TouchPhase::Cancel, pos2(82.0, SLIDER_Y + 1.0)));
        screen.tap(2, BUTTON);
        screen.frame(Vec::new());
        assert_eq!(screen.clicks, 1);
    }
}
