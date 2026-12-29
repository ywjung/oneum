//! The words of the iPhone app's intents (what Siri, the Shortcuts app and the widgets'
//! buttons say, and what can be said to Siri): the Swift files of ios/Intents against
//! the tables of the two languages. A word that is missing there is shown in English to
//! a Korean listener, and a phrase that is missing is not understood; nothing else says
//! so.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// A file of the project with "\n" at the end of its lines: git on Windows writes "\r\n".
fn read(path: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

/// The entries of a .strings file: one on a line, without escapes.
fn table(path: &str) -> BTreeMap<String, String> {
    let mut entries = BTreeMap::new();
    for line in read(path).lines() {
        if line.is_empty() || line.starts_with("/*") {
            continue;
        }
        let entry = line
            .strip_prefix('"')
            .and_then(|line| line.strip_suffix("\";"))
            .and_then(|line| line.split_once("\" = \""))
            .unwrap_or_else(|| panic!("{path}: {line}"));
        assert!(!entry.0.contains('\\') && !entry.1.contains('\\'), "{line}");
        assert!(!entry.1.trim().is_empty(), "{path}: nothing for {line}");
        let before = entries.insert(entry.0.to_string(), entry.1.to_string());
        assert!(before.is_none(), "{path}: twice: {line}");
    }
    entries
}

/// What stands between quotation marks in a Swift file, comments left out.
fn quoted(path: &str) -> Vec<String> {
    read(path)
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| {
            line.split('"')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The words that are read or spoken (they begin with a capital letter; the names of
/// requests and of pictures do not), and the phrases that can be said, both written as
/// the tables write them.
fn in_swift() -> (BTreeSet<String>, Vec<String>) {
    let (mut words, mut phrases) = (BTreeSet::new(), Vec::new());
    for file in [
        "ios/Intents/PlayerIntents.swift",
        "ios/Intents/AppShortcuts.swift",
    ] {
        for text in quoted(file) {
            if !text.starts_with(|c: char| c.is_ascii_uppercase()) {
                continue;
            }
            let text = text
                .replace("\\(.applicationName)", "${applicationName}")
                .replace("\\(\\.$playlist)", "${playlist}");
            assert!(!text.contains('\\'), "{file}: {text}");
            if text.contains("${applicationName}") {
                phrases.push(text);
            } else {
                words.insert(text);
            }
        }
    }
    (words, phrases)
}

#[test]
fn every_word_of_the_intents_is_there_in_both_languages() {
    let (words, _) = in_swift();
    assert!(words.len() > 20, "{words:?}");
    let english = table("ios/en.lproj/Localizable.strings");
    let korean = table("ios/ko.lproj/Localizable.strings");
    for (name, table) in [("en", &english), ("ko", &korean)] {
        let there: BTreeSet<String> = table.keys().cloned().collect();
        assert_eq!(there, words, "{name}");
    }
    for (key, text) in &english {
        assert_eq!(key, text, "the key is the English text");
    }
    for (key, text) in &korean {
        assert!(!text.is_ascii(), "not in Korean: {text}");
        assert_eq!(
            key.contains("${playlist}"),
            text.contains("${playlist}"),
            "{text}"
        );
    }
}

#[test]
fn every_phrase_can_be_said_in_both_languages() {
    let (_, phrases) = in_swift();
    assert!(phrases.len() >= 14, "{phrases:?}");
    let all: BTreeSet<String> = phrases.iter().cloned().collect();
    assert_eq!(all.len(), phrases.len(), "one phrase for two actions");
    for language in ["en", "ko"] {
        let table = table(&format!("ios/{language}.lproj/AppShortcuts.strings"));
        assert_eq!(table.keys().cloned().collect::<BTreeSet<_>>(), all);
        // Siri takes no phrase without the name of the app; and two actions that are
        // asked for alike cannot be told apart.
        let said: BTreeSet<&String> = table.values().collect();
        assert_eq!(said.len(), table.len(), "{language}: a phrase twice");
        for (key, phrase) in &table {
            assert!(phrase.contains("${applicationName}"), "{phrase}");
            assert_eq!(
                key.contains("${playlist}"),
                phrase.contains("${playlist}"),
                "{phrase}"
            );
        }
    }
}

/// The system takes ten such actions of an app at most, and leaves all out otherwise.
#[test]
fn there_are_no_more_shortcuts_than_the_system_takes() {
    let shortcuts = read("ios/Intents/AppShortcuts.swift")
        .matches("AppShortcut(\n")
        .count();
    assert_eq!(shortcuts, 7);
    assert!(shortcuts <= 10);
}

/// "온음" is what a Korean listener calls the app; its name on the screen is "OnEum".
#[test]
fn siri_knows_the_app_by_its_korean_name() {
    let info = read("ios/Info.plist");
    let (_, names) = info
        .split_once("<key>INAlternativeAppNames</key>")
        .expect("other names for the app");
    let (names, _) = names.split_once("</array>").expect("a list");
    assert!(names.contains("<key>INAlternativeAppName</key><string>온음</string>"));
}

/// `invalidatableContent()` on what a widget's button shows takes the press away from the
/// button: the system finds no button under the finger and opens the app instead. (Seen
/// on iOS 27.0 on 2026-12-29. No test presses a widget: this is what stands guard.)
#[test]
fn nothing_in_a_widgets_button_takes_the_press_away() {
    let swift = read("ios/Widget/OnEumWidget.swift");
    let mut buttons = 0;
    for part in swift.split("Button(intent:").skip(1) {
        // Up to the end of the view the button stands in.
        let button = &part[..part.find("\n}\n").expect("the view ends")];
        assert!(!button.contains(".invalidatableContent()"), "{button}");
        buttons += 1;
    }
    assert!(buttons > 0, "the widgets have no buttons any more?");
}
