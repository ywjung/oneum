//! Keys of a keyboard on an Android phone, as egui events.
//!
//! The Java side hands over the keys that are the app's (not the input method's) with
//! Android's key codes (`platform::android::text_input`); here they become the key
//! events the shortcuts are read from. Nothing of Android's is needed for that, so it
//! is tested on every system. So are the events for what the on-screen keyboard typed.
use crate::platform::typed::{HardKey, Typed};
use eframe::egui::{Event, Key, Modifiers};

/// The egui key for one of Android's `KeyEvent.KEYCODE_…` values, for the keys the app
/// asks for (see `InputView.forTheApp` in `android/`).
fn key_of(code: i32) -> Option<Key> {
    const LETTERS: [Key; 26] = [
        Key::A,
        Key::B,
        Key::C,
        Key::D,
        Key::E,
        Key::F,
        Key::G,
        Key::H,
        Key::I,
        Key::J,
        Key::K,
        Key::L,
        Key::M,
        Key::N,
        Key::O,
        Key::P,
        Key::Q,
        Key::R,
        Key::S,
        Key::T,
        Key::U,
        Key::V,
        Key::W,
        Key::X,
        Key::Y,
        Key::Z,
    ];
    const DIGITS: [Key; 10] = [
        Key::Num0,
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ];
    Some(match code {
        7..=16 => DIGITS[(code - 7) as usize],
        19 => Key::ArrowUp,
        20 => Key::ArrowDown,
        21 => Key::ArrowLeft,
        22 => Key::ArrowRight,
        29..=54 => LETTERS[(code - 29) as usize],
        55 => Key::Comma,
        56 => Key::Period,
        62 => Key::Space,
        66 | 160 => Key::Enter,
        67 => Key::Backspace,
        111 => Key::Escape,
        112 => Key::Delete,
        _ => return None,
    })
}

/// The key event for `key`; none for a key the app has no use for.
pub(super) fn event(key: &HardKey) -> Option<Event> {
    Some(Event::Key {
        key: key_of(key.code)?,
        physical_key: None,
        pressed: key.pressed,
        repeat: key.repeat,
        modifiers: Modifiers {
            alt: key.alt,
            ctrl: key.ctrl,
            shift: key.shift,
            mac_cmd: false,
            // What the shortcuts call "command" is Ctrl away from a Mac.
            command: key.ctrl,
        },
    })
}

/// The events for what the on-screen keyboard typed (`platform::android::text_input`):
/// its letters as text, its Backspace and Enter as keys that go down and up. A key
/// that is left down is a held key to egui, and every later press of it one of those
/// a held key sends: what is done once per press (Enter answers a question) would be
/// done for the first of them and never again (see `keys`).
pub(super) fn typed_events(typed: Typed) -> Vec<Event> {
    let key = |key| {
        [true, false]
            .map(|pressed| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::default(),
            })
            .to_vec()
    };
    match typed {
        Typed::Text(text) => vec![Event::Text(text)],
        Typed::Backspace => key(Key::Backspace),
        Typed::Enter => key(Key::Enter),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the on-screen keyboard types goes down and up: its Enter is a key that is
    /// pressed each time. (It went down and never up: to egui a key that is held, and
    /// every Enter after the first one of a held key's presses.)
    #[test]
    fn a_key_the_screen_keyboard_types_goes_down_and_up() {
        use eframe::egui;
        assert_eq!(
            typed_events(Typed::Text("가".into())),
            [Event::Text("가".into())]
        );
        // As egui and the app see them: Enter typed again is pressed again (it names
        // a playlist, then answers the next question), and so is Backspace.
        for (typed, key) in [
            (Typed::Enter, Key::Enter),
            (Typed::Backspace, Key::Backspace),
        ] {
            let ctx = egui::Context::default();
            let mut presses = crate::ui::keys::KeyPresses::default();
            for time in [1.0, 1.5, 1.6] {
                let input = egui::RawInput {
                    time: Some(time),
                    events: typed_events(typed.clone()),
                    ..Default::default()
                };
                let mut pressed = false;
                let mut output = ctx.run_ui(input, |ui| {
                    let frame = ui.ctx().cumulative_frame_nr();
                    pressed = ui.ctx().input_mut(|input| {
                        presses.begin_pass(frame, input);
                        presses.pressed(input, key)
                    });
                });
                output.textures_delta.clear();
                assert!(pressed, "{key:?} typed at {time}");
            }
        }
    }

    fn pressed(code: i32, meta: i32) -> Option<(Key, Modifiers)> {
        match event(&HardKey::from_android(code, meta, true, false))? {
            Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat: false,
                ..
            } => Some((key, modifiers)),
            other => panic!("not a key press: {other:?}"),
        }
    }

    #[test]
    fn android_key_codes_become_the_keys_of_the_shortcuts() {
        // KEYCODE_SPACE, KEYCODE_ESCAPE, KEYCODE_A, KEYCODE_Z, KEYCODE_0, KEYCODE_9.
        assert_eq!(pressed(62, 0), Some((Key::Space, Modifiers::NONE)));
        assert_eq!(pressed(111, 0), Some((Key::Escape, Modifiers::NONE)));
        assert_eq!(pressed(29, 0).map(|(key, _)| key), Some(Key::A));
        assert_eq!(pressed(54, 0).map(|(key, _)| key), Some(Key::Z));
        assert_eq!(pressed(7, 0).map(|(key, _)| key), Some(Key::Num0));
        assert_eq!(pressed(16, 0).map(|(key, _)| key), Some(Key::Num9));
        // KEYCODE_ENTER and the one of the number pad.
        assert_eq!(pressed(66, 0).map(|(key, _)| key), Some(Key::Enter));
        assert_eq!(pressed(160, 0).map(|(key, _)| key), Some(Key::Enter));
        // A key the app has no use for (KEYCODE_TAB) and one outside the table.
        assert_eq!(pressed(61, 0), None);
        assert_eq!(pressed(9999, 0), None);
    }

    #[test]
    fn ctrl_is_the_command_key_and_the_other_modifiers_are_kept() {
        // META_CTRL_ON with KEYCODE_DPAD_RIGHT: "next song".
        let (key, modifiers) = pressed(22, 0x1000).unwrap();
        assert_eq!(key, Key::ArrowRight);
        assert!(modifiers.ctrl && modifiers.command && !modifiers.shift && !modifiers.alt);
        assert!(modifiers.matches_logically(Modifiers::COMMAND));
        // META_CTRL_ON | META_SHIFT_ON with KEYCODE_PERIOD: "stop after this song".
        let (key, modifiers) = pressed(56, 0x1001).unwrap();
        assert_eq!(key, Key::Period);
        assert!(modifiers.matches_logically(Modifiers::COMMAND | Modifiers::SHIFT));
        // META_CTRL_ON | META_ALT_ON with KEYCODE_DPAD_LEFT: "back five seconds".
        let (_, modifiers) = pressed(21, 0x1002).unwrap();
        assert!(modifiers.matches_logically(Modifiers::COMMAND | Modifiers::ALT));
        // Letting go and repeating are passed on as they are.
        let released = event(&HardKey::from_android(62, 0, false, false));
        assert!(matches!(released, Some(Event::Key { pressed: false, .. })));
        let held = event(&HardKey::from_android(22, 0x1000, true, true));
        assert!(matches!(held, Some(Event::Key { repeat: true, .. })));
    }
}
