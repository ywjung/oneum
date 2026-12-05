//! What the app tells macOS and iOS it opens (the document types of
//! assets/Info.plist.in and ios/Info.plist) against what it plays. The two lists are
//! written by hand, apart from the code: this is what keeps them from drifting.
#[path = "library_support.rs"]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use support::*;

/// The kinds of audio file the app plays, by the ending of their names, with the type
/// the system knows each by. `true`: not every system the app runs on has that type
/// (or none has), so the app's Info.plist declares it itself, as imported: a
/// declaration of the system's, or of whoever the format belongs to, comes first.
const PLAYED: &[(&str, &str, bool)] = &[
    ("mp3", "public.mp3", false),
    ("mp2", "public.mp2", false),
    ("mp1", "app.oneum.mp1-audio", true),
    ("flac", "org.xiph.flac", false),
    ("wav", "com.microsoft.waveform-audio", false),
    ("aif", "public.aiff-audio", false),
    ("aiff", "public.aiff-audio", false),
    ("m4a", "com.apple.m4a-audio", false),
    ("mp4", "public.mpeg-4-audio", false),
    ("m4b", "com.apple.protected-mpeg-4-audio-b", false),
    ("ogg", "org.xiph.ogg-audio", true),
    ("oga", "org.xiph.ogg-audio", true),
    ("opus", "org.xiph.opus", true),
    ("wv", "com.wavpack.wv", true),
    ("ape", "com.monkeysaudio.ape", true),
    ("dsf", "app.oneum.dsf-audio", true),
    ("dff", "app.oneum.dsdiff-audio", true),
    ("mka", "org.matroska.mka", true),
];

/// Endings the scanner looks at that the app does not offer itself for: a protected
/// purchase (it is only counted as one the app cannot play), and a container that is
/// a film to the system (the app plays the sound of such a file in a music folder,
/// and is no viewer of films).
const NOT_OFFERED: &[&str] = &["m4p", "webm"];

fn plists() -> [(&'static str, String); 2] {
    ["assets/Info.plist.in", "ios/Info.plist"].map(|file| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{file}: {e}"));
        (file, text)
    })
}

/// The `<string>` values of the first `<array>` in `text`.
fn first_array(text: &str) -> Vec<&str> {
    let Some((_, rest)) = text.split_once("<array>") else {
        return Vec::new();
    };
    let list = rest.split_once("</array>").map_or(rest, |(list, _)| list);
    list.split("<string>")
        .skip(1)
        .filter_map(|piece| piece.split_once("</string>"))
        .map(|(value, _)| value.trim())
        .collect()
}

/// What stands behind the first `<key>key</key>` in `text`.
fn after_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.split_once(&format!("<key>{key}</key>"))
        .map(|(_, rest)| rest)
}

/// The types the audio document type of a plist lists.
fn offered(plist: &str) -> BTreeSet<&str> {
    let audio = plist
        .split_once("<string>Audio File</string>")
        .expect("a document type called Audio File")
        .1;
    first_array(after_key(audio, "LSItemContentTypes").expect("its types"))
        .into_iter()
        .collect()
}

/// The types a plist declares itself, each with the endings it gives it and whether
/// it says that the type is sound.
fn declared(plist: &str) -> BTreeMap<&str, (BTreeSet<&str>, bool)> {
    let Some(declarations) = after_key(plist, "UTImportedTypeDeclarations") else {
        return BTreeMap::new();
    };
    declarations
        .split("<key>UTTypeIdentifier</key>")
        .skip(1)
        .filter_map(|entry| {
            let name = entry.split_once("<string>")?.1.split_once("</string>")?.0;
            let endings = first_array(after_key(entry, "public.filename-extension")?);
            let sound =
                first_array(after_key(entry, "UTTypeConformsTo")?).contains(&"public.audio");
            Some((name.trim(), (endings.into_iter().collect(), sound)))
        })
        .collect()
}

/// Every kind of audio file the app plays can be opened with it from Finder and from
/// the Files app, on a Mac and on an iPhone alike: both lists name the type of each,
/// and nothing the app does not read.
#[test]
fn both_systems_are_told_of_every_kind_of_audio_file_the_app_plays() {
    let played: BTreeSet<&str> = PLAYED.iter().map(|(_, kind, _)| *kind).collect();
    for (file, plist) in plists() {
        let offered = offered(&plist);
        let missing: Vec<_> = played.difference(&offered).collect();
        let unread: Vec<_> = offered.difference(&played).collect();
        assert!(missing.is_empty(), "{file} does not offer {missing:?}");
        assert!(
            unread.is_empty(),
            "{file} offers what the app does not read: {unread:?}"
        );
    }
}

/// A type the system may not know is declared by the app, with the endings the app
/// reads under it, as sound. Without the declaration the system has no such type, and
/// offering it says nothing.
#[test]
fn a_type_the_system_may_not_know_is_declared_with_its_endings() {
    let mut wanted: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (ending, kind, _) in PLAYED.iter().filter(|(_, _, declare)| *declare) {
        wanted.entry(kind).or_default().insert(ending);
    }
    for (file, plist) in plists() {
        let declared = declared(&plist);
        for (kind, endings) in &wanted {
            let Some((given, sound)) = declared.get(kind) else {
                panic!("{file} does not declare {kind}");
            };
            assert_eq!(given, endings, "{file}: the endings of {kind}");
            assert!(sound, "{file}: {kind} is not said to be sound");
        }
        // Nothing is declared that is not offered.
        let offered = offered(&plist);
        for kind in declared.keys() {
            assert!(offered.contains(kind), "{file} declares {kind} for nothing");
        }
    }
}

/// The table above is what the scanner reads: a file of each ending is looked at as
/// audio, and one of a kind the lists must not offer is not.
#[test]
fn the_kinds_that_are_offered_are_the_kinds_the_scanner_reads() {
    let env = TestEnv::new();
    let endings: Vec<&str> = PLAYED
        .iter()
        .map(|(ending, _, _)| *ending)
        .chain(NOT_OFFERED.iter().copied())
        .collect();
    for ending in &endings {
        std::fs::write(env.music().join(format!("a.{ending}")), b"no sound").unwrap();
    }
    for other in ["a.aifc", "a.wma", "a.txt"] {
        std::fs::write(env.music().join(other), b"no sound").unwrap();
    }
    let (library, _) = env.open_scanned();
    assert_eq!(library.scan_status().files_found, endings.len() as u64);
    library.shutdown();
}
