//! Keys that are pressed, as against keys that are held.
//!
//! A key that is held down goes on sending presses (the system's key repeat). For
//! moving through a list or taking rows away that is what holding a key is for. For
//! what is done once per press it is not: play or pause, playing the row the keyboard
//! is on, the answer to a question, one step back. Held a moment too long, Space paused
//! and played on and on, Return started the song again and again (sending the whole
//! list each time), and Return on a "Delete" button answered the question that the
//! button had just asked.
//!
//! egui marks the presses a held key sends (`repeat`): those that come while it has
//! not seen the key released. That alone would not do. A release can go missing: the
//! windowing library drops the one that comes while Korean letters are being put
//! together in a field (Space, then a letter before Space is up: how a quick typist
//! types), and egui then holds the key for pressed until the window loses the
//! keyboard. Every later press of it would count as held, and Space would do nothing
//! any more. So a press that egui takes for a held key's still counts when the key
//! sent nothing for longer than a held key ever waits between two presses
//! ([`HELD_KEY_GAP`]): it was not held, it was let go of unseen.
//!
//! Space and Return do nothing anywhere that a held key should do again, and the UI
//! library itself acts on each of their presses it finds in a pass's input: it
//! presses the button (the switch, the stars) that has the keyboard, and it ends the
//! typing into a one-line field. So the presses a held Space or Return sends are
//! taken out of the pass's input before anything is drawn ([`KeyPresses::begin_pass`]):
//! a focused play button paused and played in turn, a switch flipped on and on, and
//! the name field of a question that a held Return had opened lost the keyboard at
//! the key's next press. (The space a held Space types into a field is not the key's
//! press but the text that comes with it, and stays. A field of several lines would
//! want a held Return's presses back: there is none.)
use eframe::egui::{Event, InputState, Key};
use std::collections::HashMap;

/// A held key sends its next press sooner than this after the one before, in seconds:
/// the longest wait a system lets one set before a held key repeats is about two
/// seconds (macOS; Windows: one).
const HELD_KEY_GAP: f64 = 2.5;

/// Which keys were pressed in the pass that is drawn (see the module).
#[derive(Debug, Default)]
pub(super) struct KeyPresses {
    /// When a press of a key last came, held or not (egui's time).
    last: HashMap<Key, f64>,
    /// The keys pressed in this pass.
    now: Vec<Key>,
    /// The frame `now` is of: a frame that is laid out twice is gone through once.
    frame: Option<u64>,
}

impl KeyPresses {
    /// Goes through the input of the frame `frame` (`Context::cumulative_frame_nr`),
    /// before anything in it asks [`Self::pressed`] and before anything of it is
    /// drawn: the presses a held Space or Return sends are taken out of the input
    /// (see the module).
    pub(super) fn begin_pass(&mut self, frame: u64, input: &mut InputState) {
        if self.frame == Some(frame) {
            return;
        }
        self.frame = Some(frame);
        self.now.clear();
        let time = input.time;
        input.events.retain(|event| {
            let Event::Key {
                key,
                pressed: true,
                repeat,
                ..
            } = event
            else {
                return true;
            };
            let before = self.last.insert(*key, time);
            // (What egui takes for a held key's press, of a key that sent nothing for
            // so long: its release was not seen. See the module.)
            let held = *repeat && before.is_some_and(|at| time - at < HELD_KEY_GAP);
            if !held && !self.now.contains(key) {
                self.now.push(*key);
            }
            !(held && does_nothing_held(*key))
        });
    }

    /// Whether `key` was pressed in this pass: it went down, and is not one that is
    /// held down and sends its presses. Asked with the input as it is now: a press
    /// that something before took for itself (a shortcut of the menus) is not there
    /// any more for those that ask after it.
    pub(super) fn pressed(&self, input: &InputState, key: Key) -> bool {
        self.now.contains(&key) && input.key_pressed(key)
    }
}

/// The keys whose presses do nothing while the key is held, wherever they go: what
/// they do is done once per press (see the module).
fn does_nothing_held(key: Key) -> bool {
    matches!(key, Key::Space | Key::Enter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, Modifiers, RawInput};

    fn key(key: Key, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            // (As the windowing glue sends it: egui works it out.)
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// A window's passes: each takes the input of its time, as `OneumApp::ui` does.
    struct Passes {
        ctx: egui::Context,
        presses: KeyPresses,
    }

    impl Passes {
        fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                presses: KeyPresses::default(),
            }
        }

        /// The pass at `time` with `events`: whether it has Space, and Return, pressed.
        fn pass(&mut self, time: f64, events: Vec<Event>) -> (bool, bool) {
            let input = RawInput {
                time: Some(time),
                events,
                ..Default::default()
            };
            let presses = &mut self.presses;
            let mut pressed = (false, false);
            let mut output = self.ctx.run_ui(input, |ui| {
                let frame = ui.ctx().cumulative_frame_nr();
                ui.ctx().input_mut(|input| presses.begin_pass(frame, input));
                pressed = ui.ctx().input(|input| {
                    (
                        presses.pressed(input, Key::Space),
                        presses.pressed(input, Key::Enter),
                    )
                });
            });
            output.textures_delta.clear();
            pressed
        }
    }

    /// A key that is held down is pressed once, however many presses it sends while it
    /// is held; let go of and pressed again, it is pressed again.
    #[test]
    fn a_held_key_is_pressed_once() {
        let mut window = Passes::new();
        let down = |k| vec![key(k, true)];
        assert_eq!(window.pass(1.0, down(Key::Space)), (true, false));
        // Nothing new in a pass without input.
        assert_eq!(window.pass(1.1, Vec::new()), (false, false));
        // Held: the system sends it again after a wait, then quickly.
        assert_eq!(window.pass(1.5, down(Key::Space)), (false, false));
        assert_eq!(window.pass(1.55, down(Key::Space)), (false, false));
        // Another key meanwhile is pressed (and the held one is still only held).
        assert_eq!(
            window.pass(1.6, vec![key(Key::Space, true), key(Key::Enter, true)]),
            (false, true)
        );
        // Several of its presses in one pass (a slow frame): still held.
        assert_eq!(
            window.pass(1.7, vec![key(Key::Space, true), key(Key::Space, true)]),
            (false, false)
        );
        // Let go of and pressed again, at once: pressed again.
        assert_eq!(
            window.pass(1.8, vec![key(Key::Space, false)]),
            (false, false)
        );
        assert_eq!(window.pass(1.85, down(Key::Space)), (true, false));
        // Up and down again within one pass.
        assert_eq!(
            window.pass(1.9, vec![key(Key::Space, false), key(Key::Space, true)]),
            (true, false)
        );
        // With the longest wait before a held key repeats that a system offers.
        assert_eq!(
            window.pass(10.0, vec![key(Key::Enter, false)]),
            (false, false)
        );
        assert_eq!(window.pass(11.0, down(Key::Enter)), (false, true));
        assert_eq!(window.pass(13.0, down(Key::Enter)), (false, false));
        assert_eq!(window.pass(15.0, down(Key::Enter)), (false, false));
    }

    /// A key whose release never came (see the module) is not held for ever: pressed
    /// after it sent nothing for longer than a held key would, it is pressed.
    #[test]
    fn a_key_whose_release_was_lost_is_pressed_again() {
        let mut window = Passes::new();
        let down = || vec![key(Key::Space, true)];
        assert_eq!(window.pass(1.0, down()), (true, false));
        // (Its release is lost here.) Much later it is pressed again …
        assert_eq!(window.pass(9.0, down()), (true, false));
        // … and held: its presses come quickly again.
        assert_eq!(window.pass(9.4, down()), (false, false));
        assert_eq!(window.pass(9.45, down()), (false, false));
        // Its release seen, all is as ever.
        assert_eq!(
            window.pass(9.5, vec![key(Key::Space, false)]),
            (false, false)
        );
        assert_eq!(window.pass(9.6, down()), (true, false));
    }

    /// A frame that is laid out twice has its keys once: what was pressed in it stays
    /// pressed, and what was held stays held.
    #[test]
    fn a_frame_gone_through_twice_has_its_keys_once() {
        let ctx = egui::Context::default();
        let mut presses = KeyPresses::default();
        let frame = |time: f64, events: Vec<Event>, presses: &mut KeyPresses| {
            let input = RawInput {
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut seen = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                let frame = ui.ctx().cumulative_frame_nr();
                for _ in 0..2 {
                    ui.ctx().input_mut(|input| presses.begin_pass(frame, input));
                    seen.push(ui.ctx().input(|input| presses.pressed(input, Key::Space)));
                }
            });
            output.textures_delta.clear();
            seen
        };
        assert_eq!(
            frame(1.0, vec![key(Key::Space, true)], &mut presses),
            [true; 2]
        );
        assert_eq!(
            frame(1.5, vec![key(Key::Space, true)], &mut presses),
            [false; 2]
        );
        // (A key whose release was lost, pressed again much later.)
        assert_eq!(
            frame(9.0, vec![key(Key::Space, true)], &mut presses),
            [true; 2]
        );
    }

    /// A press that a shortcut took for itself is not pressed for what asks after it
    /// (Return with the command key is "Play Next" of the menus, not the list's Return).
    #[test]
    fn a_press_that_was_taken_is_not_pressed_for_the_next() {
        let ctx = egui::Context::default();
        let mut presses = KeyPresses::default();
        let input = RawInput {
            time: Some(1.0),
            events: vec![key(Key::Enter, true)],
            ..Default::default()
        };
        let mut seen = Vec::new();
        let mut output = ctx.run_ui(input, |ui| {
            let frame = ui.ctx().cumulative_frame_nr();
            ui.ctx().input_mut(|input| presses.begin_pass(frame, input));
            seen.push(ui.ctx().input(|input| presses.pressed(input, Key::Enter)));
            assert!(
                ui.ctx()
                    .input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter))
            );
            seen.push(ui.ctx().input(|input| presses.pressed(input, Key::Enter)));
        });
        output.textures_delta.clear();
        assert_eq!(seen, [true, false]);
    }

    /// What a held key does to a control that has the keyboard: the UI library
    /// presses a focused button at every press of Space or Return it finds in the
    /// input, a held key's too. A button with the keyboard is pressed once however
    /// long the key is held (play and pause, a switch of Settings, a star more), and
    /// again when the key is let go of and pressed again.
    #[test]
    fn a_held_key_presses_a_focused_button_once() {
        for held in [Key::Space, Key::Enter] {
            let ctx = egui::Context::default();
            let mut presses = KeyPresses::default();
            let mut clicks = 0;
            let mut pass = |time: f64, events: Vec<Event>| {
                let input = RawInput {
                    time: Some(time),
                    events,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    let frame = ui.ctx().cumulative_frame_nr();
                    ui.ctx().input_mut(|input| presses.begin_pass(frame, input));
                    let button = ui.button("play");
                    button.request_focus();
                    clicks += usize::from(button.clicked());
                });
                output.textures_delta.clear();
                clicks
            };
            assert_eq!(pass(1.0, Vec::new()), 0);
            assert_eq!(pass(1.1, vec![key(held, true)]), 1, "{held:?} pressed");
            // Held: its presses come after a wait, then quickly (two in a slow frame).
            assert_eq!(pass(1.6, vec![key(held, true)]), 1, "{held:?} held");
            assert_eq!(pass(1.65, vec![key(held, true), key(held, true)]), 1);
            assert_eq!(pass(1.7, vec![key(held, false)]), 1);
            assert_eq!(pass(1.8, vec![key(held, true)]), 2, "{held:?} again");
            // Let go of and pressed again within one pass.
            assert_eq!(pass(1.9, vec![key(held, false), key(held, true)]), 3);
        }
    }

    /// Return held on a button that opens a question with a name to type: the field
    /// is given the keyboard while the key is still down, and keeps it (the UI
    /// library ends the typing into a one-line field at every Return it finds, a
    /// held key's too: the field had lost the keyboard at once, and Return then
    /// answered nothing). The next press of Return is the answer.
    #[test]
    fn a_held_return_does_not_end_the_typing_it_began() {
        let ctx = egui::Context::default();
        let mut presses = KeyPresses::default();
        let mut name = String::from("Untitled");
        // (Whether the field has the keyboard after the pass, whether Return answered.)
        let mut pass = |time: f64, events: Vec<Event>, focus: bool| {
            let input = RawInput {
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut seen = (false, false);
            let mut output = ctx.run_ui(input, |ui| {
                let frame = ui.ctx().cumulative_frame_nr();
                ui.ctx().input_mut(|input| presses.begin_pass(frame, input));
                let enter = ui.ctx().input(|input| presses.pressed(input, Key::Enter));
                let field = ui.add(egui::TextEdit::singleline(&mut name));
                if focus {
                    field.request_focus();
                }
                seen = (field.has_focus(), field.lost_focus() && enter);
            });
            output.textures_delta.clear();
            seen
        };
        // Return goes down (on the button that asks), and the question opens.
        pass(1.0, vec![key(Key::Enter, true)], false);
        assert_eq!(pass(1.02, Vec::new(), true), (true, false));
        // Still held: the field keeps the keyboard, and nothing is answered.
        assert_eq!(pass(1.5, vec![key(Key::Enter, true)], false), (true, false));
        assert_eq!(
            pass(1.55, vec![key(Key::Enter, true)], false),
            (true, false)
        );
        assert_eq!(
            pass(1.6, vec![key(Key::Enter, false)], false),
            (true, false)
        );
        // Pressed for it: the typing ends, and that is the answer.
        assert_eq!(pass(1.9, vec![key(Key::Enter, true)], false), (false, true));
    }

    /// The space a held Space types is not the key's press but the text that comes
    /// with it: a held Space goes on typing spaces into a field.
    #[test]
    fn a_held_space_goes_on_typing_spaces() {
        let ctx = egui::Context::default();
        let mut presses = KeyPresses::default();
        let mut text = String::new();
        let typed = || vec![key(Key::Space, true), Event::Text(" ".into())];
        let mut pass = |time: f64, events: Vec<Event>| {
            let input = RawInput {
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let frame = ui.ctx().cumulative_frame_nr();
                ui.ctx().input_mut(|input| presses.begin_pass(frame, input));
                let field = ui.add(egui::TextEdit::singleline(&mut text));
                if !field.has_focus() {
                    field.request_focus();
                }
            });
            output.textures_delta.clear();
        };
        pass(1.0, Vec::new());
        pass(1.1, Vec::new());
        pass(1.2, typed());
        pass(1.7, typed());
        pass(1.75, typed());
        assert_eq!(text, "   ");
    }
}
