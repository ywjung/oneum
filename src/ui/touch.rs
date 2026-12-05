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

#[derive(Debug, Default)]
pub(super) struct TouchCancels {
    followed: Option<Followed>,
}

impl TouchCancels {
    /// Ends the press of a cancelled touch in `events` (this frame's input, in order),
    /// as described in the module. `max_click_dist` is egui's: how far a tap may move.
    pub(super) fn let_go(&mut self, events: &mut Vec<Event>, max_click_dist: f32) {
        let mut i = 0;
        while i < events.len() {
            match &events[i] {
                Event::Touch { id, phase, pos, .. } => {
                    let (id, phase, pos) = (*id, *phase, *pos);
                    match (phase, self.followed) {
                        (TouchPhase::Start, None) => {
                            self.followed = Some(Followed {
                                id,
                                origin: pos,
                                at: pos,
                                pressed: false,
                            });
                        }
                        (TouchPhase::End, Some(f)) if f.id == id => self.followed = None,
                        (TouchPhase::Cancel, Some(f)) if f.id == id => {
                            self.followed = None;
                            if f.pressed {
                                let far = f.origin + Vec2::splat(max_click_dist.max(0.0) + 1.0);
                                let release = Event::PointerButton {
                                    pos: f.at,
                                    button: PointerButton::Primary,
                                    pressed: false,
                                    modifiers: Modifiers::default(),
                                };
                                events.splice(
                                    i + 1..i + 1,
                                    [Event::PointerMoved(far), release, Event::PointerGone],
                                );
                                i += 3;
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
    }
}

#[cfg(test)]
mod tests {
    use super::TouchCancels;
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
        time: f64,
        volume: f32,
        clicks: usize,
    }

    const SLIDER_Y: f32 = 610.0;
    const BUTTON: Pos2 = pos2(50.0, 50.0);

    impl Screen {
        fn new() -> Self {
            let mut screen = Self {
                ctx: Context::default(),
                cancels: TouchCancels::default(),
                time: 0.0,
                volume: 0.2,
                clicks: 0,
            };
            screen.frame(Vec::new());
            screen
        }

        /// One frame with these events, 50 ms after the one before.
        fn frame(&mut self, mut events: Vec<Event>) {
            let max_click_dist = self.ctx.options(|o| o.input_options.max_click_dist);
            self.cancels.let_go(&mut events, max_click_dist);
            self.time += 0.05;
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

        /// A tap: down in one frame, up in the next.
        fn tap(&mut self, id: u64, at: Pos2) {
            self.frame(finger(id, TouchPhase::Start, at));
            self.frame(finger(id, TouchPhase::End, at));
            self.frame(Vec::new());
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
        cancels.let_go(&mut events, 6.0);
        assert_eq!(events, before);
    }
}
