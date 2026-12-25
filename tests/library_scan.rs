//! Scanning real files in real temporary directories: formats, incremental rescans,
//! offline folders, moved/missing files, symlinks, broken files, artwork, watching.
#[path = "library_support.rs"]
mod support;

use oneum::library::{Library, LibraryError};
use oneum::model::Track;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use support::*;

fn by_title(library: &Library, title: &str) -> Arc<Track> {
    let snapshot = library.snapshot();
    let found: Vec<_> = snapshot
        .tracks
        .iter()
        .filter(|t| t.title == title)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected exactly one track titled {title:?}"
    );
    Arc::clone(found[0])
}

fn titles(library: &Library) -> Vec<String> {
    let mut titles: Vec<String> = library
        .snapshot()
        .tracks
        .iter()
        .map(|t| t.title.clone())
        .collect();
    titles.sort();
    titles
}

#[test]
fn scan_then_incremental_rescan() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 400, "Two", "Artist", "Album");
    write_wav(&music.join("b/deep/untagged song.wav"), 500, &[]);
    // Things the scanner must ignore.
    write_wav(&music.join("a/.hidden.wav"), 100, &[]);
    write_wav(&music.join("a/._one.wav"), 100, &[]);
    write_wav(&music.join(".hidden-dir/x.wav"), 100, &[]);
    fs::write(music.join("notes.txt"), b"not audio").unwrap();
    fs::write(music.join("a/track.wma"), b"not scanned by extension").unwrap();

    let notified = Arc::new(AtomicUsize::new(0));
    let library = env.open();
    {
        let notified = Arc::clone(&notified);
        library.set_notifier(Box::new(move || {
            notified.fetch_add(1, Ordering::Relaxed);
        }));
    }
    assert!(library.snapshot().is_empty());
    let generation_before = library.generation();
    let root = library.add_folder(&music).unwrap();
    assert!(
        library.scan_status().running,
        "scan must be reported as running at once"
    );
    wait_scan(&library);

    assert_eq!(titles(&library), ["One", "Two", "untagged song"]);
    assert!(library.generation() > generation_before);
    assert!(notified.load(Ordering::Relaxed) > 0);
    let status = library.scan_status();
    assert!(!status.running);
    assert_eq!(
        (status.files_found, status.files_done, status.tracks_added),
        (3, 3, 3)
    );
    assert_eq!(
        (status.tracks_updated, status.unsupported, status.errors),
        (0, 0, 0)
    );
    assert_eq!(library.debug_tag_reads(), 3);

    let untagged = by_title(&library, "untagged song");
    assert_eq!(untagged.path, music.join("b/deep/untagged song.wav"));
    assert_eq!(untagged.root_id, Some(root));
    assert!(untagged.available);
    assert_eq!(
        (untagged.codec.as_str(), untagged.container.as_str()),
        ("PCM", "WAV")
    );
    assert_eq!((untagged.sample_rate, untagged.channels), (8000, 1));
    assert_eq!(untagged.bit_depth, Some(16));
    assert_eq!(untagged.duration_ms, 500);
    assert_eq!(
        untagged.file_size,
        fs::metadata(&untagged.path).unwrap().len()
    );
    assert!(untagged.added_at > 1_600_000_000);
    assert_eq!(untagged.artist, "");

    let roots = library.roots();
    assert_eq!(roots.len(), 1);
    assert_eq!(
        (roots[0].id, roots[0].track_count, roots[0].online),
        (root, 3, true)
    );
    assert_eq!(roots[0].path, music);
    assert!(roots[0].last_scan_at.is_some());

    // Nothing changed: nothing is read again and the snapshot is not replaced.
    let one_before = by_title(&library, "One");
    let generation = library.generation();
    rescan(&library);
    assert_eq!(
        library.debug_tag_reads(),
        3,
        "unchanged files must not be re-read"
    );
    let status = library.scan_status();
    assert_eq!((status.files_found, status.files_done), (3, 3));
    assert_eq!((status.tracks_added, status.tracks_updated), (0, 0));
    assert_eq!(library.generation(), generation);

    // One file changes: only that file is read, and its row keeps its identity.
    write_tagged_wav(
        &music.join("a/one.wav"),
        700,
        "One (remaster)",
        "Artist",
        "Album",
    );
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 4);
    let status = library.scan_status();
    assert_eq!((status.tracks_added, status.tracks_updated), (0, 1));
    let one_after = by_title(&library, "One (remaster)");
    assert_eq!(one_after.id, one_before.id);
    assert_eq!(one_after.added_at, one_before.added_at);
    assert_eq!(one_after.duration_ms, 700);
    assert_eq!(library.snapshot().search("remaster").len(), 1);
    assert_eq!(library.snapshot().len(), 3);

    // A new file appears, another disappears (unreferenced: removed from the library).
    write_tagged_wav(&music.join("c/three.wav"), 200, "Three", "Artist", "Album");
    fs::remove_file(music.join("a/two.wav")).unwrap();
    rescan(&library);
    assert_eq!(
        titles(&library),
        ["One (remaster)", "Three", "untagged song"]
    );
    assert_eq!(library.debug_tag_reads(), 5);
}

#[test]
fn state_survives_reopen() {
    let env = TestEnv::new();
    write_tagged_wav(&env.music().join("one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&env.music().join("two.wav"), 400, "Two", "Artist", "Album");
    let before: Vec<Track> = {
        let (library, _) = env.open_scanned();
        let id = by_title(&library, "Two").id;
        library.set_favorite(&[id], true).unwrap();
        library.record_play(id);
        let tracks = library
            .snapshot()
            .tracks
            .iter()
            .map(|t| (**t).clone())
            .collect();
        library.shutdown();
        library.shutdown(); // idempotent
        tracks
    };
    assert_eq!(before.len(), 2);

    let (library, report) = Library::open(env.paths()).unwrap();
    assert!(report.recovered_corrupt_db.is_none());
    assert!(report.migrated_from.is_none());
    let after: Vec<Track> = library
        .snapshot()
        .tracks
        .iter()
        .map(|t| (**t).clone())
        .collect();
    assert_eq!(
        after, before,
        "tracks must come back from the database unchanged"
    );
    assert_eq!(library.debug_tag_reads(), 0);
    let two = by_title(&library, "Two");
    assert!(two.favorite);
    assert_eq!(two.play_count, 1);
    assert_eq!(library.roots().len(), 1);
    // A rescan after reopening still recognises every file as unchanged.
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 0);
}

#[test]
fn corrupt_database_is_replaced_and_reported() {
    let env = TestEnv::new();
    let paths = env.paths();
    fs::create_dir_all(&paths.data_dir).unwrap();
    fs::write(paths.data_dir.join("library.db"), noise(4096, 7)).unwrap();
    let (library, report) = Library::open(paths.clone()).unwrap();
    let aside = report
        .recovered_corrupt_db
        .expect("must report the recovery");
    assert!(aside.exists());
    assert!(library.snapshot().is_empty());
    // The fresh database is fully usable.
    write_wav(&env.music().join("a.wav"), 200, &[]);
    library.add_folder(&env.music()).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 1);
}

/// Opus, WavPack and Monkey's Audio come into the library with what they are: the
/// codec, whether they are lossless, the length, and for Opus the rate it is decoded
/// at. (Files of the repository: no ffmpeg needed.)
#[test]
fn opus_wavpack_and_monkeys_audio_are_scanned() {
    let env = TestEnv::new();
    let music = env.music();
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for name in ["gap_a.opus", "gap_a.wv", "tone_96k_24bit.wv", "silence.ape"] {
        std::fs::copy(fixtures.join(name), music.join(name)).unwrap();
    }
    // A file that only looks like WavPack by its name is not added.
    std::fs::write(music.join("not.wv"), b"wvpk and nothing else").unwrap();

    let (library, _) = env.open_scanned();
    let snapshot = library.snapshot();
    let track = |name: &str| {
        snapshot
            .tracks
            .iter()
            .find(|t| t.path == music.join(name))
            .unwrap_or_else(|| panic!("{name} not in the library"))
            .clone()
    };
    assert_eq!(snapshot.len(), 4);

    let opus = track("gap_a.opus");
    assert_eq!(
        (opus.codec.as_str(), opus.container.as_str()),
        ("Opus", "Ogg")
    );
    assert_eq!((opus.sample_rate, opus.channels), (48_000, 2));
    assert!(!opus.is_lossless());
    assert!(
        (990..=1010).contains(&opus.duration_ms),
        "{}",
        opus.duration_ms
    );

    let wv = track("gap_a.wv");
    assert_eq!(
        (wv.codec.as_str(), wv.container.as_str()),
        ("WavPack", "WavPack")
    );
    assert_eq!(
        (wv.sample_rate, wv.channels, wv.bit_depth),
        (44_100, 2, Some(16))
    );
    assert!(wv.is_lossless());
    assert_eq!(wv.duration_ms, 1_000);

    let wide = track("tone_96k_24bit.wv");
    assert_eq!(wide.sample_rate, 96_000);
    assert!(wide.is_lossless());

    let ape = track("silence.ape");
    assert_eq!((ape.codec.as_str(), ape.container.as_str()), ("APE", "APE"));
    assert_eq!(
        (ape.sample_rate, ape.channels, ape.bit_depth),
        (44_100, 2, Some(16))
    );
    assert!(ape.is_lossless());
    assert_eq!(ape.duration_ms, 4_160);

    // The new kinds are found by their names in a search.
    assert_eq!(snapshot.search("format:lossless").len(), 3);
    assert_eq!(snapshot.search("format:opus").len(), 1);
    assert_eq!(snapshot.search("format:wavpack").len(), 2);
    assert_eq!(snapshot.search("format:ape").len(), 1);
}

#[test]
fn formats_and_korean_metadata_round_trip() {
    if !ffmpeg_or_skip("formats_and_korean_metadata_round_trip") {
        return;
    }
    let env = TestEnv::new();
    let music = env.music();
    let meta = [
        ("title", "밤편지 🌙"),
        ("artist", "아이유"),
        ("album", "Palette 🎨"),
        ("album_artist", "아이유 (IU)"),
        ("track", "3/12"),
        ("disc", "1/2"),
        ("date", "2017-04-21"),
        ("genre", "K-Pop"),
    ];
    /// One fixture: file name, ffmpeg codec arguments and what the scan must report.
    struct Case {
        file: &'static str,
        args: Vec<&'static str>,
        codec: &'static str,
        container: &'static str,
        /// Bit depth for lossless formats, `None` for lossy ones.
        bit_depth: Option<u8>,
        /// False for formats whose tags cannot carry album artist and disc number.
        full_tags: bool,
    }
    let case = |file, args: &[&'static str], codec, container, bit_depth, full_tags| Case {
        file,
        args: args.to_vec(),
        codec,
        container,
        bit_depth,
        full_tags,
    };
    let mut cases = vec![
        case(
            "k.mp3",
            &["-c:a", "libmp3lame", "-b:a", "128k"],
            "MP3",
            "MP3",
            None,
            true,
        ),
        case("k.flac", &["-c:a", "flac"], "FLAC", "FLAC", Some(16), true),
        case(
            "k-aac.m4a",
            &["-c:a", "aac", "-b:a", "96k"],
            "AAC",
            "MP4",
            None,
            true,
        ),
        case(
            "k-alac.m4a",
            &["-c:a", "alac"],
            "ALAC",
            "MP4",
            Some(16),
            true,
        ),
        case(
            "k.aiff",
            &["-c:a", "pcm_s16be", "-write_id3v2", "1"],
            "PCM",
            "AIFF",
            Some(16),
            true,
        ),
        // RIFF INFO has no album artist or disc number.
        case(
            "k.wav",
            &["-c:a", "pcm_s16le"],
            "PCM",
            "WAV",
            Some(16),
            false,
        ),
    ];
    match vorbis_args() {
        Some(args) => cases.push(case("k.ogg", &args, "Vorbis", "Ogg", None, true)),
        None => eprintln!("note: Ogg Vorbis case skipped: ffmpeg has no Vorbis encoder"),
    }
    if has_encoder("libopus") {
        cases.push(case(
            "k.opus",
            &["-c:a", "libopus", "-b:a", "96k"],
            "Opus",
            "Ogg",
            None,
            true,
        ));
    } else {
        eprintln!("note: Opus case skipped: ffmpeg has no libopus encoder");
    }
    if has_encoder("wavpack") {
        cases.push(case(
            "k.wv",
            &["-c:a", "wavpack"],
            "WavPack",
            "WavPack",
            Some(16),
            true,
        ));
    } else {
        eprintln!("note: WavPack case skipped: ffmpeg has no WavPack encoder");
    }
    for case in &cases {
        ffmpeg_audio(&music.join(case.file), &case.args, &meta, None);
    }

    let (library, _) = env.open_scanned();
    let status = library.scan_status();
    assert_eq!(status.errors, 0);
    assert_eq!(status.unsupported, 0);
    let snapshot = library.snapshot();
    assert_eq!(snapshot.len(), cases.len());

    for Case {
        file,
        codec,
        container,
        bit_depth,
        full_tags,
        ..
    } in &cases
    {
        let track = snapshot
            .tracks
            .iter()
            .find(|t| t.path == music.join(file))
            .unwrap_or_else(|| panic!("{file} not in the library"));
        assert_eq!(track.title, "밤편지 🌙", "{file}");
        assert_eq!(track.artist, "아이유", "{file}");
        assert_eq!(track.album, "Palette 🎨", "{file}");
        assert_eq!(track.track_no, Some(3), "{file}");
        assert_eq!(track.year, Some(2017), "{file}");
        assert_eq!(track.genre, "K-Pop", "{file}");
        if *full_tags {
            assert_eq!(track.album_artist, "아이유 (IU)", "{file}");
            assert_eq!(track.disc_no, Some(1), "{file}");
        }
        assert_eq!(track.codec, *codec, "{file}");
        assert_eq!(track.container, *container, "{file}");
        assert_eq!(track.bit_depth, *bit_depth, "{file}");
        // Opus is decoded at 48 kHz whatever was encoded.
        let rate = if *codec == "Opus" { 48_000 } else { 44_100 };
        assert_eq!(track.sample_rate, rate, "{file}");
        assert_eq!(
            track.is_lossless(),
            bit_depth.is_some(),
            "{file}: lossless or not"
        );
        assert!(
            matches!(track.channels, 1 | 2),
            "{file}: {}",
            track.channels
        );
        assert!(
            (900..=1200).contains(&track.duration_ms),
            "{file}: duration {} ms",
            track.duration_ms
        );
        if bit_depth.is_none() {
            assert!(track.bitrate_kbps.is_some_and(|kbps| kbps > 0), "{file}");
        }
        assert!(track.available);
    }

    // Search over the scanned metadata: partial Hangul, choseong, mixed terms, emoji.
    let n = cases.len();
    assert_eq!(snapshot.search("이유").len(), n);
    assert_eq!(snapshot.search("ㅂㅍㅈ").len(), n);
    assert_eq!(snapshot.search("ㅇㅇㅇ palette").len(), n);
    assert_eq!(snapshot.search("PALETTE 밤편").len(), n);
    assert_eq!(snapshot.search("🌙").len(), n);
    assert!(snapshot.search("아이유 nothing").is_empty());

    // Every file with the full tag set belongs to one album (same title + album artist).
    let full: Vec<_> = cases.iter().filter(|c| c.full_tags).collect();
    let album_keys: std::collections::HashSet<u64> = snapshot
        .tracks
        .iter()
        .filter(|t| !t.album_artist.is_empty())
        .map(|t| t.album_key)
        .collect();
    assert_eq!(album_keys.len(), 1);
    let album = &snapshot.albums()[snapshot
        .album_index(*album_keys.iter().next().unwrap())
        .unwrap() as usize];
    // Files of the same folder and album title that lack the album-artist tag (formats
    // that cannot carry it) are shown as part of that album too.
    let same_title = snapshot
        .tracks
        .iter()
        .filter(|t| t.album == album.title)
        .count();
    assert!(album.tracks.len() >= full.len());
    assert_eq!(album.tracks.len(), same_title);
    assert_eq!(album.artist, "아이유 (IU)");
    assert_eq!(album.year, Some(2017));

    // The same data comes back from the database after a restart.
    let before: Vec<Track> = snapshot.tracks.iter().map(|t| (**t).clone()).collect();
    drop(snapshot);
    drop(library);
    let library = env.open();
    let after: Vec<Track> = library
        .snapshot()
        .tracks
        .iter()
        .map(|t| (**t).clone())
        .collect();
    assert_eq!(after, before);
}

#[test]
fn m4a_codec_is_read_from_the_content() {
    if !ffmpeg_or_skip("m4a_codec_is_read_from_the_content") {
        return;
    }
    let env = TestEnv::new();
    let music = env.music();
    // Same extension, different codecs.
    ffmpeg_audio(
        &music.join("lossy.m4a"),
        &["-c:a", "aac"],
        &[("title", "Lossy")],
        None,
    );
    ffmpeg_audio(
        &music.join("lossless.m4a"),
        &["-c:a", "alac"],
        &[("title", "Lossless")],
        None,
    );
    // The extension lies: FLAC data in a file named .mp3 is still described correctly.
    ffmpeg_audio(
        &music.join("really-flac.mp3"),
        &["-c:a", "flac", "-f", "flac"],
        &[("title", "Mislabelled")],
        None,
    );
    let (library, _) = env.open_scanned();
    let lossy = by_title(&library, "Lossy");
    assert_eq!(
        (lossy.codec.as_str(), lossy.container.as_str()),
        ("AAC", "MP4")
    );
    assert_eq!(lossy.bit_depth, None);
    let lossless = by_title(&library, "Lossless");
    assert_eq!(
        (lossless.codec.as_str(), lossless.container.as_str()),
        ("ALAC", "MP4")
    );
    assert_eq!(lossless.bit_depth, Some(16));
    let mislabelled = by_title(&library, "Mislabelled");
    assert_eq!(
        (mislabelled.codec.as_str(), mislabelled.container.as_str()),
        ("FLAC", "FLAC")
    );
}

/// MPEG Layer II is told apart from MP3 by what is in the file, whatever it is called.
#[test]
fn mpeg_layer_2_is_recognised_under_either_name() {
    if !has_encoder("mp2") {
        eprintln!("skipped: this ffmpeg has no mp2 encoder");
        return;
    }
    let env = TestEnv::new();
    let music = env.music();
    ffmpeg_audio(
        &music.join("broadcast.mp2"),
        &["-c:a", "mp2", "-b:a", "192k"],
        &[],
        None,
    );
    ffmpeg_audio(
        &music.join("misnamed.mp3"),
        &["-c:a", "mp2", "-f", "mp2"],
        &[],
        None,
    );
    ffmpeg_audio(
        &music.join("real.mp3"),
        &["-c:a", "libmp3lame", "-b:a", "128k"],
        &[],
        None,
    );
    let (library, _) = env.open_scanned();
    let status = library.scan_status();
    assert_eq!((status.unsupported, status.errors), (0, 0));
    for (title, codec) in [("broadcast", "MP2"), ("misnamed", "MP2"), ("real", "MP3")] {
        let track = by_title(&library, title);
        assert_eq!(track.codec, codec, "{title}");
        assert_eq!((track.sample_rate, track.channels), (44_100, 1), "{title}");
        assert!(
            (900..=1200).contains(&track.duration_ms),
            "{title}: {}",
            track.duration_ms
        );
    }
}

#[test]
fn unsupported_codecs_are_counted_not_added() {
    if !ffmpeg_or_skip("unsupported_codecs_are_counted_not_added") {
        return;
    }
    let env = TestEnv::new();
    let music = env.music();
    write_wav(&music.join("ok.wav"), 200, &[]);
    let mut expected_unsupported = 0;
    let mut expected_titles = vec!["ok"];
    if has_encoder("libopus") {
        // Opus plays, in an Ogg file named .ogg as well as in WebM.
        ffmpeg_audio(
            &music.join("opus.ogg"),
            &["-c:a", "libopus", "-ar", "48000", "-f", "ogg"],
            &[("title", "Opus in Ogg")],
            None,
        );
        // (ffmpeg puts a WebM file's title in the segment header, not in its tags:
        // the song goes by the file's name.)
        ffmpeg_audio(
            &music.join("Opus in WebM.webm"),
            &["-c:a", "libopus", "-ar", "48000"],
            &[],
            None,
        );
        expected_titles = vec!["Opus in Ogg", "Opus in WebM", "ok"];
    }
    if has_encoder("speex") || has_encoder("libspeex") {
        // Another codec in an Ogg file: read as Ogg, not played.
        ffmpeg_audio(
            &music.join("speex.ogg"),
            &["-c:a", "libspeex", "-ar", "16000", "-f", "ogg"],
            &[("title", "Speex")],
            None,
        );
        expected_unsupported += 1;
    }
    // AAC that goes by the same name as what plays, but that the decoder refuses:
    // 5.1, and HE-AAC (v1 and v2; only Apple's encoder writes those here).
    ffmpeg_audio(
        &music.join("aac51.m4a"),
        &["-ac", "6", "-ar", "48000", "-c:a", "aac", "-b:a", "256k"],
        &[("title", "Surround")],
        None,
    );
    expected_unsupported += 1;
    if has_encoder("aac_at") {
        for (name, profile) in [("he.m4a", "4"), ("hev2.m4a", "28")] {
            ffmpeg_audio(
                &music.join(name),
                &[
                    "-ac",
                    "2",
                    "-c:a",
                    "aac_at",
                    "-profile:a",
                    profile,
                    "-b:a",
                    "48k",
                ],
                &[("title", "High Efficiency")],
                None,
            );
            expected_unsupported += 1;
        }
    }
    let (library, _) = env.open_scanned();
    let status = library.scan_status();
    assert_eq!(titles(&library), expected_titles);
    assert_eq!(status.unsupported, expected_unsupported);
    assert_eq!(status.errors, 0);
    assert_eq!(
        status.files_found,
        expected_unsupported + expected_titles.len() as u64
    );
    for track in library.snapshot().tracks.iter() {
        if track.title.starts_with("Opus") {
            assert_eq!(track.codec, "Opus", "{}", track.title);
            assert_eq!(track.sample_rate, 48_000, "{}", track.title);
        }
    }
    assert_eq!(status.files_done, status.files_found);
}

#[test]
fn replaygain_tags_are_parsed() {
    if !ffmpeg_or_skip("replaygain_tags_are_parsed") {
        return;
    }
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::tag::ItemKey;

    let env = TestEnv::new();
    let music = env.music();
    // Vorbis comments, upper case, with unit and explicit sign.
    ffmpeg_audio(
        &music.join("rg.flac"),
        &["-c:a", "flac"],
        &[
            ("title", "RG FLAC"),
            ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.987654"),
            ("REPLAYGAIN_ALBUM_GAIN", "+1.20 dB"),
            ("REPLAYGAIN_ALBUM_PEAK", "1.000000"),
        ],
        None,
    );
    // ID3v2 TXXX frames, lower case, no space before the unit.
    ffmpeg_audio(
        &music.join("rg.mp3"),
        &["-c:a", "libmp3lame"],
        &[
            ("title", "RG MP3"),
            ("replaygain_track_gain", "-3.10dB"),
            ("replaygain_track_peak", "0.5"),
        ],
        None,
    );
    // MP4 freeform atoms (----:com.apple.iTunes:replaygain_*), written with lofty since
    // ffmpeg cannot produce them.
    let m4a = music.join("rg.m4a");
    ffmpeg_audio(&m4a, &["-c:a", "aac"], &[("title", "RG M4A")], None);
    {
        let mut tagged = lofty::read_from_path(&m4a).unwrap();
        let tag = tagged.primary_tag_mut().expect("ilst tag");
        assert!(tag.insert_text(ItemKey::ReplayGainTrackGain, "-9.25 dB".into()));
        assert!(tag.insert_text(ItemKey::ReplayGainTrackPeak, "1.050000".into()));
        assert!(tag.insert_text(ItemKey::ReplayGainAlbumGain, "-8.00 dB".into()));
        tagged.save_to_path(&m4a, WriteOptions::default()).unwrap();
    }
    ffmpeg_audio(
        &music.join("none.flac"),
        &["-c:a", "flac"],
        &[("title", "No RG")],
        None,
    );

    let (library, _) = env.open_scanned();
    let close =
        |value: Option<f32>, expected: f32| value.is_some_and(|v| (v - expected).abs() < 1e-4);

    let flac = by_title(&library, "RG FLAC").replaygain;
    assert!(close(flac.track_gain_db, -6.54), "{flac:?}");
    assert!(close(flac.track_peak, 0.987654), "{flac:?}");
    assert!(close(flac.album_gain_db, 1.2), "{flac:?}");
    assert!(close(flac.album_peak, 1.0), "{flac:?}");

    let mp3 = by_title(&library, "RG MP3").replaygain;
    assert!(close(mp3.track_gain_db, -3.1), "{mp3:?}");
    assert!(close(mp3.track_peak, 0.5), "{mp3:?}");
    assert_eq!((mp3.album_gain_db, mp3.album_peak), (None, None));

    let m4a = by_title(&library, "RG M4A").replaygain;
    assert!(close(m4a.track_gain_db, -9.25), "{m4a:?}");
    assert!(close(m4a.track_peak, 1.05), "{m4a:?}");
    assert!(close(m4a.album_gain_db, -8.0), "{m4a:?}");
    assert_eq!(m4a.album_peak, None);

    let none = by_title(&library, "No RG").replaygain;
    assert_eq!(none, Default::default());
}

#[test]
fn offline_folder_keeps_its_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 400, "Two", "Artist", "Album");
    let (library, root) = env.open_scanned();
    let ids: Vec<i64> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    assert_eq!(ids.len(), 2);

    // "Unplug the drive": the folder is gone. Nothing is deleted from the library.
    let away = env.dir.path().join("music-unplugged");
    move_to(&music, &away);
    rescan(&library);
    let snapshot = library.snapshot();
    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.tracks.iter().all(|t| !t.available));
    assert_eq!(library.roots()[0].track_count, 2);
    assert!(!library.roots()[0].online);
    for id in &ids {
        assert!(library.track(*id).is_some());
    }

    // Still offline when the app is restarted.
    drop(snapshot);
    drop(library);
    let library = env.open();
    assert!(!library.roots()[0].online);
    assert_eq!(library.snapshot().len(), 2);
    assert!(library.snapshot().tracks.iter().all(|t| !t.available));

    // "Plug it back in": same rows, available again, and no file is read again.
    move_to(&away, &music);
    rescan(&library);
    let snapshot = library.snapshot();
    assert!(library.roots()[0].online);
    assert_eq!(library.roots()[0].id, root);
    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.tracks.iter().all(|t| t.available));
    let mut back: Vec<i64> = snapshot.tracks.iter().map(|t| t.id).collect();
    back.sort();
    let mut ids = ids;
    ids.sort();
    assert_eq!(back, ids);
    assert_eq!(library.debug_tag_reads(), 0);
}

/// A music folder that goes away, or comes back, while none of its songs changes
/// (the one it has was unavailable already): the library counts as changed all the
/// same, since which songs are missing changes (a song away with its folder is not).
/// (Lists kept of the missing songs went on naming it, or not, until something else
/// changed.)
#[test]
fn a_folder_that_comes_and_goes_changes_the_library() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "A", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let a = by_title(&library, "A");
    library.set_favorite(&[a.id], true).unwrap();
    fs::remove_file(music.join("a.wav")).unwrap();
    rescan(&library);
    let missing =
        |library: &Library| -> Vec<i64> { library.missing_tracks().iter().map(|t| t.id).collect() };
    assert_eq!(missing(&library), [a.id]);

    let away = env.dir.path().join("music-unplugged");
    let before = library.generation();
    move_to(&music, &away);
    rescan(&library);
    assert!(!library.roots()[0].online);
    assert!(missing(&library).is_empty());
    assert_ne!(library.generation(), before, "the folder went");

    let before = library.generation();
    move_to(&away, &music);
    rescan(&library);
    assert!(library.roots()[0].online);
    assert_eq!(missing(&library), [a.id]);
    assert_ne!(library.generation(), before, "the folder came back");
}

#[test]
fn emptied_mount_point_does_not_wipe_the_library() {
    // A volume that unmounts but leaves its (now empty) mount point behind must not be
    // mistaken for "the user deleted everything".
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let away = env.dir.path().join("elsewhere");
    move_to(music.join("a"), &away);
    assert_eq!(fs::read_dir(&music).unwrap().count(), 0);
    rescan(&library);
    let track = by_title(&library, "One");
    assert!(!track.available);
    move_to(&away, music.join("a"));
    rescan(&library);
    assert!(by_title(&library, "One").available);
}

/// A music folder that is merely away (its path is there, none of its files are),
/// with one of its songs also in another music folder as a plain copy: the copy takes
/// over what was done with that song, and that is all it shows. The other songs of
/// the folder are kept as those of any folder that is away, and are there again when
/// it is back. (The copy was taken for proof that the folder was the one known, and
/// every other song of it that nothing was done with left the library.)
#[test]
fn a_copy_elsewhere_does_not_let_the_songs_of_a_folder_that_is_away_go() {
    let env = TestEnv::new();
    let music = env.music();
    let other = env.dir.path().join("other music");
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 400, "Two", "Artist", "Album");
    write_tagged_wav(&music.join("a/three.wav"), 500, "Three", "Artist", "Album");
    fs::create_dir_all(&other).unwrap();
    fs::copy(music.join("a/one.wav"), other.join("one.wav")).unwrap();
    let (library, _) = env.open_scanned();
    library.add_folder(&other).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 4);
    // The copy has been in the library for long (not within the minutes a move takes).
    library.debug_forget_recently_added();
    let two = by_title(&library, "Two");
    let three = by_title(&library, "Three");
    library.record_play(three.id);

    let away = env.dir.path().join("elsewhere");
    move_to(music.join("a"), &away);
    assert_eq!(fs::read_dir(&music).unwrap().count(), 0);
    rescan(&library);
    for (id, title) in [(two.id, "Two"), (three.id, "Three")] {
        let kept = library
            .track(id)
            .unwrap_or_else(|| panic!("{title} is kept: its folder is away"));
        assert!(!kept.available, "{title}");
    }
    // And at the scans after that one.
    rescan(&library);
    assert!(library.track(two.id).is_some());

    move_to(&away, music.join("a"));
    rescan(&library);
    assert!(library.track(two.id).unwrap().available);
    let back = library.track(three.id).unwrap();
    assert!(back.available);
    assert_eq!(back.play_count, 1);
}

/// The same with a copy that has only just come into the library (a collection that
/// is being brought to another music folder while the drive of the first is away):
/// the song found there is the one that went, and the others of the folder are kept.
#[test]
fn a_song_found_in_another_folder_does_not_let_the_others_of_its_folder_go() {
    let env = TestEnv::new();
    let music = env.music();
    let other = env.dir.path().join("other music");
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 400, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let one = by_title(&library, "One");
    let two = by_title(&library, "Two");
    library.record_play(one.id);

    // The drive goes (its mount point stays), and a copy of one song is put into
    // another music folder, which is scanned first.
    let away = env.dir.path().join("elsewhere");
    fs::create_dir_all(&other).unwrap();
    fs::copy(music.join("a/one.wav"), other.join("one.wav")).unwrap();
    move_to(music.join("a"), &away);
    let other_root = library.add_folder(&other).unwrap();
    wait_scan(&library);
    rescan(&library);

    let found = library.track(one.id).expect("the song that was found");
    assert_eq!(found.path, other.join("one.wav"));
    assert_eq!(found.root_id, Some(other_root));
    assert_eq!(found.play_count, 1);
    let kept = library
        .track(two.id)
        .expect("not found: kept, its folder is away");
    assert!(!kept.available);

    move_to(&away, music.join("a"));
    rescan(&library);
    assert!(library.track(two.id).unwrap().available);
}

/// A folder in doubt (none of the files known before were found: another drive at
/// its path?) with files that came since: one of those found again under a new name
/// shows nothing about the songs from before, which stay in doubt. (It ended the
/// doubt, and the songs from before left the library.)
#[test]
fn a_newer_file_renamed_in_a_folder_in_doubt_does_not_end_the_doubt() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("old.wav"), 1000, "Old", "Band", "Then");
    let (library, _) = env.open_scanned();
    let old = by_title(&library, "Old");
    let real = env.dir.path().join("the drive");
    fs::create_dir_all(&real).unwrap();
    move_to(music.join("old.wav"), real.join("old.wav"));
    write_tagged_wav(&music.join("new1.wav"), 1100, "New One", "Band", "Now");
    write_tagged_wav(&music.join("new2.wav"), 1200, "New Two", "Band", "Now");
    rescan(&library);
    assert!(!library.track(old.id).unwrap().available, "kept, in doubt");
    let new1 = by_title(&library, "New One");
    let new2 = by_title(&library, "New Two");
    library.debug_forget_recently_added();

    move_to(music.join("new1.wav"), music.join("renamed.wav"));
    fs::remove_file(music.join("new2.wav")).unwrap();
    rescan(&library);
    let renamed = library.track(new1.id).expect("the renamed file's row");
    assert_eq!(renamed.path, music.join("renamed.wav"));
    assert!(
        library.track(new2.id).is_none(),
        "a file that came since and went goes"
    );
    let kept = library.track(old.id).expect("still kept, in doubt");
    assert!(!kept.available);

    // The drive is back: the song from before is there as it was.
    move_to(real.join("old.wav"), music.join("old.wav"));
    rescan(&library);
    assert!(library.track(old.id).unwrap().available);
}

#[test]
fn moved_file_is_relinked() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("x/song a.wav"),
        300,
        "Song A",
        "Artist",
        "Album",
    );
    write_tagged_wav(
        &music.join("x/song b.wav"),
        400,
        "Song B",
        "Artist",
        "Album",
    );
    write_wav(&music.join("x/untagged take.wav"), 550, &[]);
    let (library, root) = env.open_scanned();
    let a = by_title(&library, "Song A");
    let b = by_title(&library, "Song B");
    let untagged = by_title(&library, "untagged take");
    library.set_favorite(&[a.id], true).unwrap();
    library.record_play(a.id);
    let playlist = library.create_playlist("mix").unwrap();
    library
        .add_to_playlist(playlist, &[a.id, b.id, a.id])
        .unwrap();
    assert_eq!(library.debug_tag_reads(), 3);

    // Rename and move one tagged file, rename the untagged one.
    fs::create_dir_all(music.join("y")).unwrap();
    move_to(music.join("x/song a.wav"), music.join("y/renamed a.wav"));
    move_to(
        music.join("x/untagged take.wav"),
        music.join("x/final take.wav"),
    );
    rescan(&library);

    assert_eq!(library.snapshot().len(), 3);
    let moved = library.track(a.id).expect("the row survives the move");
    assert_eq!(moved.path, music.join("y/renamed a.wav"));
    assert!(moved.available);
    assert!(moved.favorite);
    assert_eq!(moved.play_count, 1);
    assert_eq!(moved.added_at, a.added_at);
    assert_eq!(moved.root_id, Some(root));
    assert_eq!(moved.title, "Song A");
    // Albums without an album artist are identified by folder, so the key follows.
    assert_ne!(moved.album_key, a.album_key);
    let items: Vec<i64> = library
        .playlist_items(playlist)
        .iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(items, [a.id, b.id, a.id]);
    assert_eq!(library.recent_plays(10), [a.id]);

    // The untagged file keeps its row too; its title follows the new file name.
    let renamed = library.track(untagged.id).expect("untagged row survives");
    assert_eq!(renamed.path, music.join("x/final take.wav"));
    assert_eq!(renamed.title, "final take");
    // Only the two files at new paths were read.
    assert_eq!(library.debug_tag_reads(), 5);

    // The relink is persistent.
    drop(library);
    let library = env.open();
    assert_eq!(library.snapshot().len(), 3);
    assert_eq!(
        library.track(a.id).unwrap().path,
        music.join("y/renamed a.wav")
    );
    assert!(library.track(a.id).unwrap().favorite);
}

/// Another song in the place of one that went is not that song, however alike the
/// two files are in everything but their sound (the same length to the millisecond,
/// codec, rate, channels and bits): what the listener did with the old one (stars, a
/// heart, plays, a place in a playlist) stays with the old one, which is missing, and
/// the new one begins with nothing.
#[test]
fn another_song_of_the_same_shape_does_not_take_over_the_plays() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("x/old.wav"),
        12_000,
        "Old Song",
        "Old Artist",
        "Album",
    );
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let old = by_title(&library, "Old Song");
    library.record_play(old.id);
    library.set_favorite(&[old.id], true).unwrap();
    library.set_rating(&[old.id], 5).unwrap();
    let playlist = library.create_playlist("Kept").unwrap();
    library.add_to_playlist(playlist, &[old.id]).unwrap();

    fs::remove_file(music.join("x/old.wav")).unwrap();
    write_wav_of(
        &music.join("x/new.wav"),
        12_000,
        20,
        &[
            ("INAM", "New Song"),
            ("IART", "New Artist"),
            ("IPRD", "Album"),
        ],
    );
    rescan(&library);

    let new = by_title(&library, "New Song");
    assert_ne!(new.id, old.id, "another song is a song of its own");
    assert_eq!(new.play_count, 0);
    assert!(!new.favorite);
    assert_eq!(new.rating, 0);
    let kept = library
        .track(old.id)
        .expect("the old song is kept: it has stars");
    assert_eq!(kept.title, "Old Song");
    assert!(!kept.available);
    assert_eq!((kept.play_count, kept.favorite, kept.rating), (1, true, 5));
    let listed: Vec<_> = library
        .playlist_items(playlist)
        .iter()
        .map(|i| i.track_id)
        .collect();
    assert_eq!(listed, vec![old.id]);
}

/// The print of a file's sound is the same whatever its tags say and wherever it
/// lies, and another for another sound. Silence in front is not what it is made of.
#[test]
fn a_sound_print_is_of_the_sound_alone() {
    use oneum::audio::decoder::sound_print;
    let env = TestEnv::new();
    let dir = env.music();
    write_tagged_wav(&dir.join("a.wav"), 12_000, "One", "Artist", "Album");
    write_tagged_wav(&dir.join("sub/b.wav"), 12_000, "Two", "Another", "Else");
    write_wav(&dir.join("c.wav"), 12_000, &[]);
    write_wav_of(&dir.join("d.wav"), 12_000, 20, &[("INAM", "One")]);
    let print = sound_print(&dir.join("a.wav")).expect("a print");
    assert_eq!(sound_print(&dir.join("sub/b.wav")), Some(print));
    assert_eq!(sound_print(&dir.join("c.wav")), Some(print));
    assert_ne!(sound_print(&dir.join("d.wav")), Some(print));

    // Eight seconds of silence in front of two different sounds: more than a print
    // is made of. The prints are of what follows, and of how long the silence was.
    let silent_then = |name: &str, period: u32, silence_ms: usize| {
        let tone = dir.join("tone.wav");
        write_wav_of(&tone, 4_000, period, &[]);
        let mut bytes = fs::read(&tone).unwrap();
        fs::remove_file(&tone).unwrap();
        let silence = vec![0u8; 8_000 * 2 * silence_ms / 1_000];
        let data_at = bytes.len() - 4_000 * 8 * 2;
        bytes.splice(data_at..data_at, silence.iter().copied());
        let (riff, data) = (bytes.len() as u32 - 8, (bytes.len() - data_at) as u32);
        bytes[4..8].copy_from_slice(&riff.to_le_bytes());
        bytes[data_at - 4..data_at].copy_from_slice(&data.to_le_bytes());
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        sound_print(&path).expect("a print")
    };
    let one = silent_then("s1.wav", 40, 8_000);
    assert_ne!(one, silent_then("s2.wav", 20, 8_000));
    assert_ne!(one, silent_then("s3.wav", 40, 9_000));
    assert_eq!(one, silent_then("s4.wav", 40, 8_000));

    // No print: a file that is not there, one that is no audio, silence alone.
    assert_eq!(sound_print(&dir.join("none.wav")), None);
    fs::write(dir.join("text.flac"), b"not audio at all").unwrap();
    assert_eq!(sound_print(&dir.join("text.flac")), None);
    let tone = dir.join("z.wav");
    write_wav(&tone, 1_000, &[]);
    let mut bytes = fs::read(&tone).unwrap();
    let data_at = bytes.len() - 8_000 * 2;
    bytes[data_at..].fill(0);
    fs::write(&tone, bytes).unwrap();
    assert_eq!(sound_print(&tone), None);
}

/// The same for the formats whose tags lie around or among the audio in other ways:
/// a copy with other tags (the audio copied as it is, as a tagger leaves it) has the
/// print of the first, another tone of the same length has another.
#[test]
fn a_sound_print_survives_new_tags_in_every_format() {
    use oneum::audio::decoder::sound_print;
    if !ffmpeg_or_skip("a_sound_print_survives_new_tags_in_every_format") {
        return;
    }
    let env = TestEnv::new();
    let dir = env.music();
    let ffmpeg = |args: &[&str]| {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run ffmpeg");
        assert!(
            output.status.success(),
            "ffmpeg {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let mut formats: Vec<(&str, Vec<&str>)> = vec![
        ("flac", vec!["-c:a", "flac"]),
        ("mp3", vec!["-c:a", "libmp3lame", "-b:a", "128k"]),
        ("m4a", vec!["-c:a", "aac", "-b:a", "128k"]),
        ("aiff", vec!["-c:a", "pcm_s16be"]),
        ("opus", vec!["-c:a", "libopus", "-b:a", "96k"]),
        // (Decoded by the app's own reader: the print is of its first samples.)
        ("wv", vec!["-c:a", "wavpack"]),
    ];
    if let Some(vorbis) = vorbis_args() {
        formats.push(("ogg", vorbis));
    }
    let mut checked = 0;
    for (extension, codec) in formats {
        let encoder = codec[1];
        if !has_encoder(encoder) {
            eprintln!("note: {extension} left out: ffmpeg has no {encoder} encoder");
            continue;
        }
        let path = |name: &str| dir.join(format!("{name}.{extension}"));
        let text = |name: &str| path(name).to_string_lossy().into_owned();
        for (name, frequency) in [("first", 440), ("other", 660)] {
            let tone = format!("sine=frequency={frequency}:duration=12:sample_rate=48000");
            let mut args = vec!["-f", "lavfi", "-i", tone.as_str()];
            args.extend(codec.iter().copied());
            let (title, to) = (format!("title={name}"), text(name));
            args.extend(["-metadata", title.as_str(), to.as_str()]);
            ffmpeg(&args);
        }
        let (from, to) = (text("first"), text("retagged"));
        ffmpeg(&[
            "-i",
            from.as_str(),
            "-c",
            "copy",
            "-metadata",
            "title=A much longer title than the first one had, to move what follows",
            "-metadata",
            "artist=Somebody Else",
            "-metadata",
            "album=Another Album",
            to.as_str(),
        ]);
        let print = sound_print(&path("first"));
        assert!(print.is_some(), "{extension}: no print");
        assert_ne!(
            fs::read(path("first")).unwrap(),
            fs::read(path("retagged")).unwrap(),
            "{extension}: the copy is the same file"
        );
        assert_eq!(
            sound_print(&path("retagged")),
            print,
            "{extension}: new tags"
        );
        assert_ne!(
            sound_print(&path("other")),
            print,
            "{extension}: another tone"
        );
        checked += 1;
    }
    assert!(checked >= 2, "only {checked} formats could be made");
}

/// A file a tagger has given new tags and moved in one go (Picard, say) is another
/// size with another title. Its sound (the same length to the millisecond, codec, rate,
/// channels, bits, and the same print) is not enough for the scan to take it for the
/// song that went: a print is of the start of the audio alone. The song stays missing
/// with its plays, and the file is offered for it as one of the same sound, linked
/// when the listener chooses it.
#[test]
fn a_file_retagged_and_moved_is_offered_by_its_sound() {
    use oneum::library::relink::Likeness;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("x/c.wav"), 12_000, "Song C", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let c = by_title(&library, "Song C");
    library.record_play(c.id);
    library.record_play(c.id);

    fs::remove_file(music.join("x/c.wav")).unwrap();
    write_tagged_wav(
        &music.join("y/Artist - Song C (Remastered).wav"),
        12_000,
        "Song C (Remastered)",
        "The Artist",
        "Album (Deluxe)",
    );
    rescan(&library);

    let kept = library
        .track(c.id)
        .expect("the song is kept: it was played");
    assert!(!kept.available, "not linked by the scan");
    assert_eq!(kept.play_count, 2);
    let retagged = by_title(&library, "Song C (Remastered)");
    assert_ne!(retagged.id, c.id);
    assert_eq!(retagged.play_count, 0);
    let offered: Vec<_> = library
        .relink_candidates(c.id)
        .iter()
        .map(|candidate| (candidate.track.id, candidate.likeness))
        .collect();
    assert_eq!(offered, [(retagged.id, Likeness::SameSound)]);
    library
        .link_missing(c.id, retagged.id)
        .expect("linked by hand");
    assert_eq!(library.track(retagged.id).unwrap().play_count, 2);
}

/// Another recording under the same tags, of the same size and length (another take
/// written over the old file's name, say), is not the song that went where their
/// prints tell them apart: the old song keeps its plays, stars and heart, and the
/// file that came is a song of its own.
#[test]
fn a_file_of_the_same_tags_and_size_with_other_audio_is_not_taken() {
    let env = TestEnv::new();
    let music = env.music();
    let tags = [("INAM", "Song"), ("IART", "Artist"), ("IPRD", "Album")];
    write_wav_of(&music.join("x/song.wav"), 12_000, 40, &tags);
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let old = by_title(&library, "Song");
    library.record_play(old.id);
    library.set_favorite(&[old.id], true).unwrap();
    library.set_rating(&[old.id], 4).unwrap();

    fs::remove_file(music.join("x/song.wav")).unwrap();
    write_wav_of(&music.join("y/song.wav"), 12_000, 20, &tags);
    rescan(&library);

    let kept = library.track(old.id).expect("the old song is kept");
    assert!(!kept.available);
    assert_eq!((kept.play_count, kept.favorite, kept.rating), (1, true, 4));
    let snapshot = library.snapshot();
    let new: Vec<_> = snapshot
        .tracks
        .iter()
        .filter(|t| t.available && t.title == "Song")
        .collect();
    assert_eq!(new.len(), 1);
    assert_ne!(new[0].id, old.id);
    assert_eq!(
        (new[0].play_count, new[0].favorite, new[0].rating),
        (0, false, 0)
    );
}

/// A file whose audio was changed where it lies, with its size and its time kept (a
/// tool that sets the loudness inside the frames and keeps the file's time, say),
/// then moved: its size, length, tags and time say it is the file that went, and the
/// print made of it before the change does not make it another song. (Nor is it read
/// for its sound: a renamed folder is not read file by file.)
#[test]
fn a_file_changed_in_place_and_moved_keeps_its_plays() {
    let env = TestEnv::new();
    let music = env.music();
    let tags = [("INAM", "Song"), ("IART", "Artist"), ("IPRD", "Album")];
    let path = music.join("x/song.wav");
    write_wav_of(&path, 12_000, 40, &tags);
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let old = by_title(&library, "Song");
    library.record_play(old.id);

    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let other = env.dir.path().join("other.wav");
    write_wav_of(&other, 12_000, 20, &tags);
    let bytes = fs::read(&other).unwrap();
    assert_eq!(bytes.len() as u64, fs::metadata(&path).unwrap().len());
    fs::write(&path, bytes).unwrap();
    set_modified(&path, time);
    fs::create_dir_all(music.join("y")).unwrap();
    move_to(&path, music.join("y/song.wav"));
    rescan(&library);

    let moved = library.track(old.id).expect("the song is kept");
    assert!(moved.available, "linked to its file where it went");
    assert_eq!(moved.path, music.join("y/song.wav"));
    assert_eq!(moved.play_count, 1);
    assert_eq!(library.snapshot().len(), 1);
}

/// Every file of a music folder given new tags and names in one go (a tagger that
/// moves files), each now another size: the scan links none of them by its sound,
/// but by their sound it knows that their files are not lost with a drive. So a song
/// nothing was done with goes (its file is the new one), and the one that was played
/// stays, missing, to be linked by hand. (Every old song was kept for good beside the
/// new ones, as the folder was taken for another drive.)
#[test]
fn a_folder_retagged_and_moved_whole_lets_its_old_songs_go() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("x/c.wav"), 12_000, "Song C", "Artist", "Album");
    write_tagged_wav(&music.join("x/d.wav"), 13_000, "Song D", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let c = by_title(&library, "Song C");
    let d = by_title(&library, "Song D");
    library.record_play(c.id);

    for (old, new, millis) in [
        ("c", "Song C (Remastered)", 12_000),
        ("d", "Song D (Remastered)", 13_000),
    ] {
        fs::remove_file(music.join(format!("x/{old}.wav"))).unwrap();
        write_tagged_wav(
            &music.join(format!("y/{new}.wav")),
            millis,
            new,
            "The Artist",
            "Album (Deluxe)",
        );
    }
    rescan(&library);

    assert!(
        library.track(d.id).is_none(),
        "the song nothing was done with went"
    );
    let kept = library.track(c.id).expect("the played song stays");
    assert!(!kept.available);
    let missing: Vec<i64> = library.missing_tracks().iter().map(|t| t.id).collect();
    assert_eq!(missing, [c.id]);
    assert_eq!(library.snapshot().len(), 3);
}

/// A song that was only played (no heart, stars or playlist), its file given new tags
/// and a new name, in a folder whose other files stayed as they were: it is kept,
/// missing, for as long as the file that holds its sound is there, scan after scan,
/// also once that file is changed again (its kept print is then of an earlier state),
/// and is linked by hand with its plays. (It went with the scan, plays and all, and
/// was never offered; then it went once the file that held it was changed.)
#[test]
fn a_played_song_retagged_and_moved_waits_to_be_linked() {
    use oneum::library::relink::Likeness;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("x/c.wav"), 12_000, "Song C", "Artist", "Album");
    write_tagged_wav(
        &music.join("x/stays.wav"),
        11_000,
        "Stays",
        "Artist",
        "Album",
    );
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let c = by_title(&library, "Song C");
    library.record_play(c.id);
    library.record_play(c.id);

    let holder = music.join("y/Song C (Remastered).wav");
    fs::remove_file(music.join("x/c.wav")).unwrap();
    write_tagged_wav(
        &holder,
        12_000,
        "Song C (Remastered)",
        "The Artist",
        "Album (Deluxe)",
    );
    rescan(&library);
    rescan(&library);
    library.fill_sound_prints();
    rescan(&library);
    // The file that holds its sound is given other tags again.
    write_tagged_wav(
        &holder,
        12_000,
        "Song C (2026 Remaster)",
        "The Artist",
        "Album (Deluxe)",
    );
    rescan(&library);

    let kept = library.track(c.id).expect("kept to be linked");
    assert!(!kept.available);
    assert_eq!(kept.play_count, 2);
    let retagged = by_title(&library, "Song C (2026 Remaster)");
    assert_eq!(retagged.path, holder);
    let offered: Vec<_> = library
        .relink_candidates(c.id)
        .iter()
        .map(|candidate| (candidate.track.id, candidate.likeness))
        .collect();
    assert_eq!(offered, [(retagged.id, Likeness::SameSound)]);
    library.link_missing(c.id, retagged.id).unwrap();
    assert_eq!(library.track(retagged.id).unwrap().play_count, 2);

    // A song that was played and whose sound no other file holds (its own file, still
    // in the library as the scan begins, does not count) goes as it did.
    let stays = by_title(&library, "Stays");
    library.fill_sound_prints();
    library.record_play(stays.id);
    fs::remove_file(music.join("x/stays.wav")).unwrap();
    rescan(&library);
    assert!(library.track(stays.id).is_none());
}

/// Two copies of a song (the same sound under other tags) that go in one scan, one of
/// them played: neither holds the other's sound, as neither is there any more. (The
/// played one was kept as a missing song with nothing to link it to.)
#[test]
fn two_copies_that_go_together_do_not_keep_each_other() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/song.wav"), 12_000, "Song", "Artist", "Album");
    write_tagged_wav(
        &music.join("b/song.wav"),
        12_000,
        "Song (Copy)",
        "Someone",
        "Other",
    );
    write_tagged_wav(&music.join("c/stays.wav"), 300, "Stays", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let played = by_title(&library, "Song");
    let copy = by_title(&library, "Song (Copy)");
    library.record_play(played.id);

    fs::remove_file(music.join("a/song.wav")).unwrap();
    fs::remove_file(music.join("b/song.wav")).unwrap();
    rescan(&library);
    assert!(
        library.track(played.id).is_none(),
        "nothing holds its sound"
    );
    assert!(library.track(copy.id).is_none());
    assert!(library.missing_tracks().is_empty());
}

/// Of a folder whose known files are all gone, one song found again under other tags
/// (by its sound) lets that song go, not the others: the folder may be another drive
/// mounted where it was (a copy made before a tagger renamed everything, say), and a
/// song that is not found again is kept in doubt. (One such file ended the doubt for
/// the whole folder, and every song not on that drive went.)
#[test]
fn one_song_found_again_does_not_let_the_others_go() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("x/a.wav"), 12_000, "Song A", "Artist", "Album");
    write_tagged_wav(&music.join("x/b.wav"), 13_000, "Song B", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let a = by_title(&library, "Song A");
    let b = by_title(&library, "Song B");

    fs::remove_file(music.join("x/a.wav")).unwrap();
    fs::remove_file(music.join("x/b.wav")).unwrap();
    write_tagged_wav(
        &music.join("y/Song A (Remastered).wav"),
        12_000,
        "Song A (Remastered)",
        "The Artist",
        "Album (Deluxe)",
    );
    rescan(&library);

    assert!(library.track(a.id).is_none(), "found again: it goes");
    let kept = library.track(b.id).expect("not found again: kept in doubt");
    assert!(!kept.available);
}

/// Two files of one length and format that begin alike (as far as a print reads,
/// about four seconds of these files) and are other music after, under other tags:
/// the scan does not take the one that came for the one that went. It is offered
/// for it, to be heard.
#[test]
fn a_file_that_only_begins_as_the_one_that_went_is_not_taken() {
    let env = TestEnv::new();
    let music = env.music();
    write_wav_turning(
        &music.join("x/old.wav"),
        12_000,
        (5_000, 40),
        40,
        &[("INAM", "Old"), ("IART", "Artist"), ("IPRD", "Album")],
    );
    let (library, _) = env.open_scanned();
    library.fill_sound_prints();
    let old = by_title(&library, "Old");
    library.record_play(old.id);

    fs::remove_file(music.join("x/old.wav")).unwrap();
    write_wav_turning(
        &music.join("y/new.wav"),
        12_000,
        (5_000, 40),
        20,
        &[("INAM", "New"), ("IART", "Someone"), ("IPRD", "Other")],
    );
    rescan(&library);

    let kept = library.track(old.id).expect("the old song is kept");
    assert!(!kept.available);
    assert_eq!(kept.play_count, 1);
    let new = by_title(&library, "New");
    assert_ne!(new.id, old.id);
    assert_eq!(new.play_count, 0);
    assert!(
        library
            .relink_candidates(old.id)
            .iter()
            .any(|candidate| candidate.track.id == new.id)
    );
}

/// A file opened by itself (not in a music folder), played, and then moved into a
/// music folder is there as a new song when the folder is scanned: what was done with
/// it goes over to that one before the old one goes, instead of going with it.
#[test]
fn a_file_opened_by_itself_and_moved_into_a_music_folder_keeps_its_plays() {
    let env = TestEnv::new();
    let music = env.music();
    let downloads = music.parent().unwrap().join("downloads");
    write_tagged_wav(&downloads.join("x.wav"), 3_000, "Song X", "Artist", "Album");
    let library = env.open();
    let opened = library.import_files(&[downloads.join("x.wav")]);
    assert_eq!(opened.len(), 1);
    library.record_play(opened[0]);
    library.record_play(opened[0]);
    library.set_favorite(&opened, true).unwrap();
    fs::create_dir_all(&music).unwrap();
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    move_to(downloads.join("x.wav"), music.join("x.wav"));
    rescan(&library);

    let snapshot = library.snapshot();
    let found: Vec<_> = snapshot
        .tracks
        .iter()
        .filter(|t| t.title == "Song X")
        .collect();
    assert_eq!(found.len(), 1, "one song");
    assert_eq!(found[0].path, music.join("x.wav"));
    assert_eq!(found[0].play_count, 2);
    assert!(found[0].favorite);
}

/// The same where the music folder has had a copy of the song for long: the file that
/// has just come is the one that was moved, as for a file moved between music folders.
/// Taken for one of two that could be it, the song was gone with all that was done with
/// it.
#[test]
fn a_file_opened_by_itself_and_moved_beside_an_older_copy_keeps_its_plays() {
    let env = TestEnv::new();
    let music = env.music();
    let downloads = music.parent().unwrap().join("downloads");
    write_tagged_wav(&music.join("old.wav"), 900, "Song X", "Artist", "Album");
    fs::create_dir_all(&downloads).unwrap();
    fs::copy(music.join("old.wav"), downloads.join("x.wav")).unwrap();
    write_tagged_wav(&downloads.join("y.wav"), 700, "Song Y", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let opened = library.import_files(&[downloads.join("x.wav")])[0];
    library.record_play(opened);
    library.record_play(opened);
    library.debug_forget_recently_added();

    move_to(downloads.join("x.wav"), music.join("new.wav"));
    rescan(&library);
    let song = library.track(opened).expect("the song is still there");
    assert_eq!(song.path, music.join("new.wav"));
    assert!(song.available);
    assert_eq!(song.play_count, 2);
    assert_eq!(library.snapshot().len(), 2, "it, and the older copy");
}

/// A folder renamed only in the case of its letters, on a disk that does not tell the
/// cases apart: the files answer to both spellings, the walk meets them under the new
/// one. Each stays one song, with what the listener did with it. (Where the disk does
/// tell the cases apart, the rename is a move like any other.)
#[test]
fn a_folder_renamed_only_in_its_letters_case_does_not_double_its_songs() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("iu/song a.wav"), 300, "Song A", "IU", "Album");
    write_tagged_wav(&music.join("iu/song b.wav"), 400, "Song B", "IU", "Album");
    let (library, _) = env.open_scanned();
    let a = by_title(&library, "Song A");
    library.set_favorite(&[a.id], true).unwrap();
    library.record_play(a.id);
    let playlist = library.create_playlist("mix").unwrap();
    library.add_to_playlist(playlist, &[a.id]).unwrap();

    move_to(music.join("iu"), music.join("IU"));
    rescan(&library);
    assert_eq!(library.snapshot().len(), 2, "no song is there twice");
    let after = library.track(a.id).expect("the row is the one it was");
    assert_eq!(after.path, music.join("IU/song a.wav"));
    assert!(after.available && after.favorite);
    assert_eq!(after.play_count, 1);
    assert_eq!(library.playlist_items(playlist).len(), 1);
    // And it stays so.
    rescan(&library);
    assert_eq!(library.snapshot().len(), 2);
    assert_eq!(
        library.track(a.id).unwrap().path,
        music.join("IU/song a.wav")
    );
}

/// The same rename of a folder whose songs are the tracks of a CUE sheet. A sheet's
/// track is no file that the disk could be asked about under its name: that the old
/// spelling is the new one's is known by what the walk met.
#[test]
fn a_sheets_folder_renamed_only_in_its_letters_case_does_not_double_its_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("live/image.wav"), 6000, "Whole", "IU", "Live");
    fs::write(
        music.join("live/image.cue"),
        "PERFORMER \"IU\"\nTITLE \"Live\"\nFILE \"image.wav\" WAVE\n\
         \x20 TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    write_tagged_wav(&music.join("other.wav"), 300, "Other", "Someone", "Else");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["First", "Other", "Second"]);
    let first = by_title(&library, "First");
    library.set_favorite(&[first.id], true).unwrap();
    library.record_play(first.id);
    let playlist = library.create_playlist("mix").unwrap();
    library.add_to_playlist(playlist, &[first.id]).unwrap();

    move_to(music.join("live"), music.join("LIVE"));
    rescan(&library);
    assert_eq!(
        titles(&library),
        ["First", "Other", "Second"],
        "no track is there twice"
    );
    let after = library.track(first.id).expect("the row is the one it was");
    assert_eq!(after.path, music.join("LIVE/image.cue/01"));
    assert!(after.available && after.favorite);
    assert_eq!(after.play_count, 1);
    assert_eq!(library.playlist_items(playlist).len(), 1);
    // And it stays so.
    rescan(&library);
    assert_eq!(titles(&library), ["First", "Other", "Second"]);
    assert_eq!(
        library.track(first.id).unwrap().path,
        music.join("LIVE/image.cue/01")
    );
}

/// A file whose name changed only in the case of its letters and that got a CUE sheet,
/// both between two scans: the sheet's tracks take its place as they do for a file that
/// kept its name, and take over what was done with it. (On a disk that does not tell
/// the names apart the old one still answered: the song stayed in the library beside
/// its own tracks, for good.)
#[test]
fn a_file_renamed_in_its_letters_case_gives_way_to_its_new_sheet() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("live/image.wav"), 6000, "Whole", "IU", "Live");
    write_tagged_wav(&music.join("other.wav"), 300, "Other", "Someone", "Else");
    let (library, _) = env.open_scanned();
    let whole = by_title(&library, "Whole");
    library.set_favorite(&[whole.id], true).unwrap();

    move_to(music.join("live/image.wav"), music.join("live/Image.wav"));
    if !music.join("live/image.wav").exists() {
        // (Another file's name on this disk: a song that went, and one that came.)
        return;
    }
    fs::write(
        music.join("live/Image.cue"),
        "PERFORMER \"IU\"\nTITLE \"Live\"\nFILE \"Image.wav\" WAVE\n\
         \x20 TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["First", "Other", "Second"]);
    assert!(by_title(&library, "First").favorite && by_title(&library, "Second").favorite);
    rescan(&library);
    assert_eq!(titles(&library), ["First", "Other", "Second"]);
}

/// The same rename seen by the watcher while the app runs: it asks for the folder
/// under both spellings (on a disk that does not tell them apart both are there).
/// Scanned in part like that, the songs are still each one song.
#[test]
fn a_folder_renamed_in_its_letters_case_while_watched_does_not_double_its_songs() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("iu/song a.wav"), 300, "Song A", "IU", "Album");
    write_tagged_wav(&music.join("iu/song b.wav"), 400, "Song B", "IU", "Album");
    let (library, _) = env.open_scanned();
    let a = by_title(&library, "Song A");
    library.record_play(a.id);

    move_to(music.join("iu"), music.join("IU"));
    library.debug_rescan_dirs(&[music.join("iu"), music.join("IU")]);
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 2, "no song is there twice");
    let after = library.track(a.id).expect("the row is the one it was");
    assert!(after.available);
    assert_eq!(after.play_count, 1);
    // Asked for again under the new spelling alone, the same.
    library.debug_rescan_dirs(&[music.join("IU")]);
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 2);
}

/// A file opened under another spelling of its path than the one the library has for
/// it (here the disk's spelling of now, after a rename in the letters' case that no
/// scan has seen yet; elsewhere a playlist's spelling, on a system that hands a path
/// back as it was asked for) is the song the library has: one file, one song.
#[test]
fn a_file_opened_under_another_spelling_is_the_song_the_library_has() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("iu/song a.wav"), 300, "Song A", "IU", "Album");
    fs::write(
        music.join("iu/live.cue"),
        "FILE \"live.wav\" WAVE\n\
         \x20 TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    write_tagged_wav(&music.join("iu/live.wav"), 6000, "Whole", "IU", "Live");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["First", "Second", "Song A"]);
    let a = by_title(&library, "Song A");
    let second = by_title(&library, "Second");
    let reads = library.debug_tag_reads();

    move_to(music.join("iu"), music.join("IU"));
    if !music.join("iu/song a.wav").exists() {
        // A disk that tells the cases apart: the files are given both names.
        fs::create_dir(music.join("iu")).unwrap();
        for name in ["song a.wav", "live.cue", "live.wav"] {
            fs::hard_link(music.join("IU").join(name), music.join("iu").join(name)).unwrap();
        }
    }
    assert_eq!(
        library.import_files(&[music.join("IU/song a.wav")]),
        [a.id],
        "the file under the other spelling"
    );
    // A sheet's track, as a playlist of this app names it.
    assert_eq!(
        library.import_files(&[music.join("IU/live.cue/02")]),
        [second.id],
        "the sheet's track under the other spelling"
    );
    assert_eq!(
        titles(&library),
        ["First", "Second", "Song A"],
        "no second song for the same file"
    );
    assert_eq!(library.debug_tag_reads(), reads, "nothing was read again");
}

/// A collection brought to another music folder the careful way: copied, the new
/// folder added and scanned, and only then the old files taken away. The songs are in
/// the library twice in between; when the old files go, what the listener did with
/// them goes over to the copies (which are plainly the same files), not away.
#[test]
fn files_copied_to_another_folder_take_over_when_the_old_ones_go() {
    let env = TestEnv::new();
    let old = env.music();
    let new = env.dir.path().join("new music");
    write_tagged_wav(&old.join("album/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&old.join("album/two.wav"), 400, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let one = by_title(&library, "One");
    library.set_favorite(&[one.id], true).unwrap();
    library.set_rating(&[one.id], 4).unwrap();
    library.record_play(one.id);
    let playlist = library.create_playlist("mix").unwrap();
    library.add_to_playlist(playlist, &[one.id]).unwrap();

    // The copy, long before the old files go (not within the minutes a move takes).
    fs::create_dir_all(new.join("album")).unwrap();
    for name in ["one.wav", "two.wav"] {
        fs::copy(old.join("album").join(name), new.join("album").join(name)).unwrap();
    }
    let new_root = library.add_folder(&new).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 4);
    library.debug_forget_recently_added();

    // The copy is a song of its own by now (it may be the one that is playing).
    let copy = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.path == new.join("album/one.wav"))
        .expect("the copy")
        .clone();
    assert!(!copy.favorite && copy.id != one.id);

    fs::remove_dir_all(old.join("album")).unwrap();
    rescan(&library);
    assert_eq!(library.snapshot().len(), 2, "one of each again");
    assert!(
        library.track(one.id).is_none(),
        "the row of the file that went"
    );
    let after = library.track(copy.id).expect("the copy keeps its row");
    assert_eq!(after.path, new.join("album/one.wav"));
    assert_eq!(after.root_id, Some(new_root));
    assert!(after.available && after.favorite);
    assert_eq!((after.rating, after.play_count), (4, 1));
    assert_eq!(after.added_at, one.added_at.min(copy.added_at));
    let items: Vec<i64> = library
        .playlist_items(playlist)
        .iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(items, [copy.id]);
}

/// A file without tags that has a heart goes while two new copies of it are there: it
/// is not told which of them it is, and stays missing. Once one of the two is deleted,
/// the other is plainly it, in the very scan that finds that out. (That scan looked for
/// the file first and let the deleted copy go afterwards. The heart came back with the
/// next scan of any folder, if one came within two minutes, and else never.)
#[test]
fn a_doubt_about_a_missing_file_ends_with_the_copy_that_made_it() {
    let env = TestEnv::new();
    let music = env.music();
    write_wav(&music.join("take.wav"), 300, &[]);
    write_wav(&music.join("stays.wav"), 400, &[]);
    let (library, _) = env.open_scanned();
    let song = by_title(&library, "take").id;
    library.set_favorite(&[song], true).unwrap();
    library.record_play(song);

    fs::copy(music.join("take.wav"), music.join("copy.wav")).unwrap();
    fs::copy(music.join("take.wav"), music.join("spare.wav")).unwrap();
    fs::remove_file(music.join("take.wav")).unwrap();
    rescan(&library);
    assert_eq!(
        library.missing_tracks().len(),
        1,
        "it may be either of them"
    );

    fs::remove_file(music.join("copy.wav")).unwrap();
    rescan(&library);
    assert!(library.missing_tracks().is_empty());
    let now = library.track(song).unwrap();
    assert_eq!(now.path, music.join("spare.wav"));
    assert_eq!((now.favorite, now.play_count), (true, 1));
    assert_eq!(library.snapshot().len(), 2);
}

/// Two copies of one song in the library, each with something done with it, and one of
/// the file left: another name in the same folder (one copy moved, one deleted), or a
/// copy in the folder that stays when theirs is taken out of the library. What was done
/// with both is the song's that is there. (With two that went it was taken for unclear
/// whose file it was: nothing was handed over, and with the folder both songs' stars,
/// plays and places in playlists were gone.)
#[test]
fn what_was_done_with_two_copies_goes_to_the_one_that_is_left() {
    for folder_goes in [false, true] {
        let env = TestEnv::new();
        let music = env.music();
        let other = env.dir.path().join("other");
        write_tagged_wav(&music.join("a/one.wav"), 300, "Song", "Artist", "Album");
        fs::create_dir_all(music.join("b")).unwrap();
        fs::copy(music.join("a/one.wav"), music.join("b/two.wav")).unwrap();
        write_tagged_wav(&music.join("stays.wav"), 400, "Stays", "Artist", "Album");
        write_tagged_wav(&other.join("else.wav"), 500, "Else", "Artist", "Album");
        let library = env.open();
        let root = library.add_folder(&music).unwrap();
        wait_scan(&library);
        library.add_folder(&other).unwrap();
        wait_scan(&library);
        let at = |path: PathBuf| {
            let snapshot = library.snapshot();
            let track = snapshot.tracks.iter().find(|t| t.path == path);
            track.expect("a song at the path").id
        };
        let one = at(music.join("a/one.wav"));
        let two = at(music.join("b/two.wav"));
        let playlist = library.create_playlist("Mix").unwrap();
        library.add_to_playlist(playlist, &[one]).unwrap();
        library.record_play(one);
        library.set_rating(&[two], 4).unwrap();
        library.record_play(two);

        let left = if folder_goes {
            let left = other.join("three.wav");
            fs::copy(music.join("a/one.wav"), &left).unwrap();
            rescan(&library);
            library.remove_folder(root).unwrap();
            left
        } else {
            let left = music.join("three.wav");
            move_to(music.join("a/one.wav"), &left);
            fs::remove_file(music.join("b/two.wav")).unwrap();
            rescan(&library);
            left
        };
        let song = library.track(at(left)).unwrap();
        assert_eq!((song.rating, song.play_count), (4, 2), "{folder_goes}");
        let items = library.playlist_items(playlist);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].track_id, song.id);
        assert!(library.missing_tracks().is_empty());
        assert_eq!(library.snapshot().len(), if folder_goes { 2 } else { 3 });
    }
}

/// Another take under the same tags and of the same length (and so of the same size,
/// as WAV files are) in another music folder: when the folder of the first goes, its
/// stars and plays do not go over to the other take, whose sound is known to be other.
#[test]
fn removing_a_folder_does_not_hand_marks_to_another_take() {
    let env = TestEnv::new();
    let old = env.music();
    let new = env.dir.path().join("new music");
    let tags = [("INAM", "Take"), ("IART", "Artist"), ("IPRD", "Album")];
    write_wav_of(&old.join("take.wav"), 12_000, 40, &tags);
    write_wav_of(&new.join("take.wav"), 12_000, 20, &tags);
    let library = env.open();
    let old_root = library.add_folder(&old).unwrap();
    wait_scan(&library);
    library.add_folder(&new).unwrap();
    wait_scan(&library);
    library.fill_sound_prints();
    let at = |path: &Path| {
        library
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.path == path)
            .cloned()
            .unwrap()
    };
    let (first, other) = (at(&old.join("take.wav")), at(&new.join("take.wav")));
    assert_eq!(first.file_size, other.file_size);
    library.set_rating(&[first.id], 5).unwrap();
    library.record_play(first.id);

    library.remove_folder(old_root).unwrap();
    let after = library.track(other.id).expect("the other take stays");
    assert_eq!((after.rating, after.play_count), (0, 0));
}

/// The same with the two takes of one modification time (unpacked from one archive,
/// say): the prints kept of the two are compared before their times are looked at.
/// (Files of one size and time were taken for one file.)
#[test]
fn two_takes_of_one_time_are_told_apart_by_their_prints() {
    let env = TestEnv::new();
    let old = env.music();
    let new = env.dir.path().join("new music");
    let tags = [("INAM", "Take"), ("IART", "Artist"), ("IPRD", "Album")];
    write_wav_of(&old.join("take.wav"), 12_000, 40, &tags);
    write_wav_of(&new.join("take.wav"), 12_000, 20, &tags);
    let time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for path in [old.join("take.wav"), new.join("take.wav")] {
        set_modified(&path, time);
    }
    let library = env.open();
    let old_root = library.add_folder(&old).unwrap();
    wait_scan(&library);
    library.add_folder(&new).unwrap();
    wait_scan(&library);
    library.fill_sound_prints();
    let at = |path: &Path| {
        library
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.path == path)
            .cloned()
            .unwrap()
    };
    let (first, other) = (at(&old.join("take.wav")), at(&new.join("take.wav")));
    assert_eq!(
        (first.file_size, first.mtime_ns),
        (other.file_size, other.mtime_ns)
    );
    library.set_rating(&[first.id], 5).unwrap();

    library.remove_folder(old_root).unwrap();
    let after = library.track(other.id).expect("the other take stays");
    assert_eq!(after.rating, 0);
}

/// The prints of a folder's songs are made when the folder comes back, though it was
/// away while the library went through the files without one (as it does after it is
/// opened): its songs are there again, and are found by the scan thread once that
/// scan is done. (Nothing told it to look: the scan brought no new file and changed
/// none, and the prints waited for the next start.)
#[test]
fn sound_prints_are_made_for_a_folder_that_comes_back() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 12_000, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 13_000, "Two", "Artist", "Album");
    let database = env.paths().data_dir.join("library.db");
    {
        let (library, _) = env.open_scanned();
        assert_eq!(library.snapshot().len(), 2);
        library.shutdown();
    }
    // No print was made yet, and the drive is away at the next start.
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute("DELETE FROM prints", [])
        .unwrap();
    let away = env.dir.path().join("music-unplugged");
    move_to(&music, &away);
    let library = env.open();
    rescan(&library);
    assert!(library.snapshot().tracks.iter().all(|t| !t.available));
    let prints = || -> i64 {
        rusqlite::Connection::open(&database)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM prints WHERE print IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(prints(), 0);

    move_to(&away, &music);
    rescan(&library);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
    assert_eq!(library.debug_tag_reads(), 0, "no file was read again");
    wait_until("the prints of the folder's songs", TIMEOUT, || {
        prints() == 2
    });
}

/// The same where no print of the take that leaves was made yet (it is read then,
/// as its file is still there): its stars do not go over to the other take either.
#[test]
fn a_take_that_leaves_without_a_print_is_read_for_its_sound() {
    let env = TestEnv::new();
    let old = env.music();
    let new = env.dir.path().join("new music");
    let tags = [("INAM", "Take"), ("IART", "Artist"), ("IPRD", "Album")];
    write_wav_of(&old.join("take.wav"), 12_000, 40, &tags);
    write_wav_of(&new.join("take.wav"), 12_000, 20, &tags);
    // (Written within one tick of the disk's clock, as Windows has them, two files of
    // one name, size and time are one file and its copy to the library.)
    set_modified(
        &new.join("take.wav"),
        std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    );
    let library = env.open();
    let old_root = library.add_folder(&old).unwrap();
    wait_scan(&library);
    library.add_folder(&new).unwrap();
    wait_scan(&library);
    let first = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.path == old.join("take.wav"))
        .cloned()
        .unwrap();
    let other = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.path == new.join("take.wav"))
        .cloned()
        .unwrap();
    library.set_rating(&[first.id], 5).unwrap();

    library.remove_folder(old_root).unwrap();
    assert_eq!(library.track(other.id).unwrap().rating, 0);
}

/// The same, with the old folder taken out of the library instead of its files being
/// deleted: the copies in the folder that stays take over what was done with the
/// songs; a song nothing was done with simply goes with its folder.
#[test]
fn removing_a_folder_hands_its_songs_marks_to_their_copies_elsewhere() {
    let env = TestEnv::new();
    let old = env.music();
    let new = env.dir.path().join("new music");
    write_tagged_wav(&old.join("album/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&old.join("album/two.wav"), 400, "Two", "Artist", "Album");
    write_tagged_wav(
        &old.join("album/only here.wav"),
        500,
        "Only",
        "Artist",
        "Album",
    );
    fs::create_dir_all(new.join("album")).unwrap();
    for name in ["one.wav", "two.wav"] {
        fs::copy(old.join("album").join(name), new.join("album").join(name)).unwrap();
    }
    let library = env.open();
    let old_root = library.add_folder(&old).unwrap();
    wait_scan(&library);
    let one = by_title(&library, "One");
    let only = by_title(&library, "Only");
    library.set_favorite(&[one.id, only.id], true).unwrap();
    library.record_play(one.id);
    let playlist = library.create_playlist("mix").unwrap();
    library
        .add_to_playlist(playlist, &[one.id, only.id])
        .unwrap();
    let new_root = library.add_folder(&new).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 5);

    let copy = library
        .snapshot()
        .tracks
        .iter()
        .find(|t| t.path == new.join("album/one.wav"))
        .expect("the copy")
        .clone();

    library.remove_folder(old_root).unwrap();
    let snapshot = library.snapshot();
    assert_eq!(snapshot.len(), 2, "the folder that stays has two songs");
    let after = library.track(copy.id).expect("the copy keeps its row");
    assert_eq!(after.path, new.join("album/one.wav"));
    assert_eq!(after.root_id, Some(new_root));
    assert!(after.favorite);
    assert_eq!(after.play_count, 1);
    // The songs of the folder went with it; the one without a copy took its place
    // in the playlist with it.
    assert!(library.track(one.id).is_none() && library.track(only.id).is_none());
    let items: Vec<i64> = library
        .playlist_items(playlist)
        .iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(items, [copy.id]);
    // It holds after a restart.
    drop(library);
    let library = env.open();
    assert_eq!(library.snapshot().len(), 2);
    assert!(library.track(copy.id).unwrap().favorite);
}

/// Discs kept in folders of their own (`CD1`, `CD2`) are one album. Where the files
/// carry no disc number, the folder's number is the disc: the album plays disc after
/// disc, not track 1 of each, then track 2 of each.
#[test]
fn discs_in_folders_of_their_own_play_one_after_the_other() {
    let env = TestEnv::new();
    let music = env.music();
    for (disc, base) in [("CD1", 300), ("CD2", 400)] {
        for n in 1..=3u32 {
            write_wav(
                &music.join(format!("The Set/{disc}/{n:02}.wav")),
                base + n * 10,
                &[
                    ("INAM", &format!("{disc} song {n}")),
                    ("IART", "Artist"),
                    ("IPRD", "The Set"),
                    ("ITRK", &n.to_string()),
                ],
            );
        }
    }
    let (library, _) = env.open_scanned();
    let snapshot = library.snapshot();
    assert_eq!(snapshot.albums().len(), 1, "one album");
    let titles: Vec<&str> = snapshot.albums()[0]
        .tracks
        .iter()
        .map(|&i| snapshot.tracks[i as usize].title.as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "CD1 song 1",
            "CD1 song 2",
            "CD1 song 3",
            "CD2 song 1",
            "CD2 song 2",
            "CD2 song 3"
        ]
    );
    let second = by_title(&library, "CD2 song 1");
    assert_eq!(second.disc_no, None, "the files say nothing of discs");
    assert_eq!(oneum::library::disc_of(&second), 2);
}

#[test]
fn missing_files_follow_the_keep_or_remove_policy() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("in playlist.wav"), 300, "In Playlist", "A", "B");
    write_tagged_wav(&music.join("favourite.wav"), 350, "Favourite", "A", "B");
    write_tagged_wav(&music.join("plain.wav"), 400, "Plain", "A", "B");
    write_tagged_wav(&music.join("stays.wav"), 450, "Stays", "A", "B");
    let (library, _) = env.open_scanned();
    let in_playlist = by_title(&library, "In Playlist");
    let favourite = by_title(&library, "Favourite");
    let plain = by_title(&library, "Plain");
    let playlist = library.create_playlist("keep").unwrap();
    library
        .add_to_playlist(playlist, &[in_playlist.id])
        .unwrap();
    library.set_favorite(&[favourite.id], true).unwrap();

    let saved = fs::read(music.join("in playlist.wav")).unwrap();
    for name in ["in playlist.wav", "favourite.wav", "plain.wav"] {
        fs::remove_file(music.join(name)).unwrap();
    }
    rescan(&library);

    // Referenced tracks stay, marked unavailable; the unreferenced one is removed.
    assert_eq!(titles(&library), ["Favourite", "In Playlist", "Stays"]);
    assert!(!library.track(in_playlist.id).unwrap().available);
    assert!(!library.track(favourite.id).unwrap().available);
    assert!(library.track(plain.id).is_none());
    assert!(by_title(&library, "Stays").available);
    assert_eq!(library.playlist_items(playlist).len(), 1);
    // The files that remain on disk were never touched.
    assert!(music.join("stays.wav").exists());

    // When the file comes back, the same row becomes available again.
    fs::write(music.join("in playlist.wav"), saved).unwrap();
    rescan(&library);
    let back = library.track(in_playlist.id).unwrap();
    assert!(back.available);
    assert_eq!(library.snapshot().len(), 3);
}

/// A link in a music folder to another place in the same folder (a "Favourites"
/// folder of links), or into another music folder, leads to songs that are scanned
/// where they are: it is not followed, and they are not in the library twice.
#[test]
fn a_link_to_music_that_is_scanned_anyway_adds_nothing_twice() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("Artist/Album/a.wav"),
        300,
        "Song A",
        "Artist",
        "Album",
    );
    let other = env.dir.path().join("other-music");
    write_tagged_wav(&other.join("b.wav"), 300, "Song B", "Artist", "Album");
    fs::create_dir_all(music.join("Favourites")).unwrap();
    link_to_folder(music.join("Artist/Album"), music.join("Favourites/Best"));
    link_to_folder(&other, music.join("Favourites/Other"));
    let (library, _) = env.open_scanned();
    library.add_folder(&other).unwrap();
    wait_scan(&library);
    rescan(&library);
    assert_eq!(titles(&library), ["Song A", "Song B"]);
    assert_eq!(
        by_title(&library, "Song A").path,
        music.join("Artist/Album/a.wav")
    );
    assert_eq!(by_title(&library, "Song B").path, other.join("b.wav"));
}

/// Such a link is no more followed when it is scanned alone, as the watcher asks for
/// the moment the link is made (what it reports is the link, which is a folder to
/// look at): the songs it leads to are scanned where they are. Nor is a link that
/// leads above the music folder. (Scanned alone, either was followed, and the songs
/// were in the library twice from then on.)
#[test]
fn a_link_that_is_not_followed_is_not_followed_when_scanned_alone() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("Artist/Album/a.wav"),
        300,
        "Song A",
        "Artist",
        "Album",
    );
    write_tagged_wav(
        &music.join("Artist/Album/Disc 2/b.wav"),
        300,
        "Song B",
        "Artist",
        "Album",
    );
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Song A", "Song B"]);

    fs::create_dir_all(music.join("Favourites")).unwrap();
    link_to_folder(music.join("Artist/Album"), music.join("Favourites/Best"));
    link_to_folder(env.dir.path(), music.join("Favourites/Up"));
    library.debug_rescan_dirs(&[music.join("Favourites/Best"), music.join("Favourites/Up")]);
    wait_scan(&library);
    assert_eq!(titles(&library), ["Song A", "Song B"]);
    // Nor a folder that lies behind such a link.
    library.debug_rescan_dirs(&[music.join("Favourites/Best/Disc 2")]);
    wait_scan(&library);
    assert_eq!(titles(&library), ["Song A", "Song B"]);
    rescan(&library);
    assert_eq!(titles(&library), ["Song A", "Song B"]);
    assert_eq!(
        by_title(&library, "Song A").path,
        music.join("Artist/Album/a.wav")
    );
}

/// A link in a music folder that leads to another drive is remembered while the
/// library runs: the place it leads to is watched, and a file opened there is known
/// as the song under the link. It stays remembered when the link is scanned alone, as
/// the watcher asks for when something changes at the top of the linked folder. (It
/// was forgotten then: the place was watched no longer, and a file opened there was
/// in the library a second time.)
#[test]
fn a_followed_link_scanned_alone_is_still_known() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("here.wav"), 300, "Here", "A", "B");
    let external = env.dir.path().join("external");
    write_tagged_wav(&external.join("far.wav"), 320, "Far", "A", "B");
    link_to_folder(&external, music.join("ext"));
    let (library, _) = env.open_scanned();
    let far = by_title(&library, "Far");
    assert_eq!(far.path, music.join("ext/far.wav"));

    write_tagged_wav(&external.join("new.wav"), 340, "New", "A", "B");
    library.debug_rescan_dirs(&[music.join("ext")]);
    wait_scan(&library);
    assert_eq!(by_title(&library, "New").path, music.join("ext/new.wav"));
    assert_eq!(library.import_files(&[external.join("far.wav")]), [far.id]);
    assert_eq!(titles(&library), ["Far", "Here", "New"]);

    // A link that is no link any more (a folder in its place) is forgotten: what is
    // opened where it led is a file of its own.
    remove_link(music.join("ext"));
    write_tagged_wav(&music.join("ext/far.wav"), 320, "Far", "A", "B");
    write_tagged_wav(&music.join("ext/new.wav"), 340, "New", "A", "B");
    library.debug_rescan_dirs(&[music.join("ext")]);
    wait_scan(&library);
    assert_eq!(titles(&library), ["Far", "Here", "New"]);
    let opened = library.import_files(&[external.join("far.wav")]);
    assert_eq!(opened.len(), 1);
    assert_ne!(opened, [far.id]);
    assert_eq!(titles(&library), ["Far", "Far", "Here", "New"]);
}

/// The links a scan followed are kept from one run to the next: a file opened where
/// such a link leads, before the folder's first scan of the run has been through, is
/// the song under the link. (The links were known only from a walk of the run that
/// had finished: until then such a file went in a second time, by itself, and no
/// scan took it out again.)
#[test]
fn a_followed_link_is_known_from_the_start_of_the_next_run() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("here.wav"), 300, "Here", "A", "B");
    let external = env.dir.path().join("external");
    write_tagged_wav(&external.join("far.wav"), 320, "Far", "A", "B");
    link_to_folder(&external, music.join("ext"));
    let (library, _) = env.open_scanned();
    let far = by_title(&library, "Far");
    assert_eq!(far.path, music.join("ext/far.wav"));
    drop(library);

    // Opened again, and nothing scanned yet.
    let library = env.open();
    assert_eq!(library.import_files(&[external.join("far.wav")]), [far.id]);
    assert_eq!(titles(&library), ["Far", "Here"]);
}

/// A link whose drive is away leads nowhere, and is a followed link all the same: it
/// stays known through the scans that find it so (and through a restart), and a file
/// opened where it led, once the drive is back, is the song under the link. (A scan
/// that did not get through the link forgot it.)
#[test]
fn a_followed_link_whose_drive_is_away_stays_known() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("here.wav"), 300, "Here", "A", "B");
    let external = env.dir.path().join("external");
    let away = env.dir.path().join("away");
    write_tagged_wav(&external.join("far.wav"), 320, "Far", "A", "B");
    link_to_folder(&external, music.join("ext"));
    let (library, _) = env.open_scanned();
    let far = by_title(&library, "Far");

    move_to(&external, &away);
    rescan(&library);
    assert!(
        library.track(far.id).is_some_and(|t| !t.available),
        "away with its drive"
    );
    move_to(&away, &external);
    assert_eq!(library.import_files(&[external.join("far.wav")]), [far.id]);
    assert!(library.track(far.id).is_some_and(|t| t.available));
    assert_eq!(titles(&library), ["Far", "Here"]);

    // The same when the app was closed and opened meanwhile.
    move_to(&external, &away);
    rescan(&library);
    drop(library);
    let library = env.open();
    rescan(&library);
    assert!(library.track(far.id).is_some_and(|t| !t.available));
    move_to(&away, &external);
    assert_eq!(library.import_files(&[external.join("far.wav")]), [far.id]);
    assert_eq!(titles(&library), ["Far", "Here"]);
}

/// A drive that a link in a music folder leads to was away when the app started and
/// comes back while it runs, and goes again: the songs behind the link are there
/// again, and away again, without anything else happening in the folder. (Nothing
/// looked: the folder itself neither came nor went, and a place that is not there
/// is not watched. The songs stayed unavailable until the app was started again.)
#[test]
fn a_linked_drive_that_comes_back_is_noticed() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("here.wav"), 300, "Here", "A", "B");
    let external = env.dir.path().join("external");
    let away = env.dir.path().join("away");
    write_tagged_wav(&external.join("far.wav"), 320, "Far", "A", "B");
    link_to_folder(&external, music.join("ext"));
    let (library, _) = env.open_scanned();
    let far = by_title(&library, "Far");
    drop(library);

    move_to(&external, &away);
    let library = env.open();
    rescan(&library);
    assert!(library.track(far.id).is_some_and(|t| !t.available));
    library.start_watching();
    // (Past the scan that follows the beginning of a watch, which would find the
    // drive too.)
    std::thread::sleep(Duration::from_secs(7));
    assert!(library.track(far.id).is_some_and(|t| !t.available));

    move_to(&away, &external);
    wait_until("the songs behind the link to be back", TIMEOUT, || {
        library.track(far.id).is_some_and(|t| t.available)
    });
    move_to(&external, &away);
    wait_until("the songs behind the link to be away", TIMEOUT, || {
        library.track(far.id).is_some_and(|t| !t.available)
    });
    assert_eq!(titles(&library), ["Far", "Here"]);
}

/// What is kept of the followed links is not trusted blindly when the library is
/// opened: a link that is no link any more (a folder in its place), or that says
/// another place now, is none, and a record that cannot be read is no record. A file
/// opened where such a link led is then a file of its own.
#[test]
fn a_recorded_link_that_is_not_that_link_any_more_is_not_trusted() {
    for change in ["a folder in its place", "leads elsewhere", "record damaged"] {
        let env = TestEnv::new();
        let music = env.music();
        write_tagged_wav(&music.join("here.wav"), 300, "Here", "A", "B");
        let external = env.dir.path().join("external");
        write_tagged_wav(&external.join("far.wav"), 320, "Far", "A", "B");
        link_to_folder(&external, music.join("ext"));
        let (library, _) = env.open_scanned();
        let far = by_title(&library, "Far");
        drop(library);

        match change {
            "a folder in its place" => {
                remove_link(music.join("ext"));
                write_tagged_wav(&music.join("ext/far.wav"), 320, "Far", "A", "B");
            }
            "leads elsewhere" => {
                let other = env.dir.path().join("other");
                write_tagged_wav(&other.join("far.wav"), 320, "Far", "A", "B");
                remove_link(music.join("ext"));
                link_to_folder(&other, music.join("ext"));
            }
            _ => {
                let database =
                    rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
                let changed = database
                    .execute(
                        "UPDATE kv SET value = '[{\"root\": \"x\"' WHERE key = 'followed_links'",
                        [],
                    )
                    .unwrap();
                assert_eq!(changed, 1, "the links are kept");
            }
        }
        let library = env.open();
        let opened = library.import_files(&[external.join("far.wav")]);
        assert_eq!(opened.len(), 1, "{change}");
        assert_ne!(opened, [far.id], "{change}");
        // The scan that follows writes the record anew.
        rescan(&library);
        drop(library);
        let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
        let record: String = database
            .query_row(
                "SELECT value FROM kv WHERE key = 'followed_links'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let links: Vec<serde_json::Value> = serde_json::from_str(&record).expect(change);
        let expected = usize::from(change != "a folder in its place");
        assert_eq!(links.len(), expected, "{change}: {record}");
    }
}

/// A file that could not be read once (no right to read it; a network share that did
/// not answer) is read again when the library is scanned again: fixing what was wrong
/// does not change the file's time, and the song stayed out until the app restarted.
#[test]
fn a_file_that_could_not_be_read_is_tried_again_by_a_rescan() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "Song A", "Artist", "Album");
    write_tagged_wav(&music.join("locked.wav"), 300, "Locked", "Artist", "Album");
    let locked = Unreadable::new(&music.join("locked.wav"));
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Song A"]);
    drop(locked);
    rescan(&library);
    assert_eq!(titles(&library), ["Locked", "Song A"]);
}

/// Tags edited by a tool that keeps the file's time as it was (as some taggers can)
/// leave the file the same size with the same time: a rescan the listener asks for
/// still reads it again, by the time its entry last changed on the disk.
/// (Not on Windows, where the standard library does not tell that time and the app
/// goes by size and time alone.)
#[cfg(unix)]
#[test]
fn a_rescan_reads_tags_edited_without_a_new_file_time() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "Song A", "Artist", "Album");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Song A"]);
    let modified = fs::metadata(music.join("a.wav"))
        .unwrap()
        .modified()
        .unwrap();
    // (The times are compared in whole seconds.)
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write_tagged_wav(&music.join("a.wav"), 300, "Song Z", "Artist", "Album");
    set_modified(&music.join("a.wav"), modified);
    rescan(&library);
    assert_eq!(titles(&library), ["Song Z"]);
}

/// A reading that could not be written (the database refused it: locked by another
/// program, the disk full) is one to make again: the scan it was made by is not
/// recorded as one that saw the folder, so the next one still finds what changed
/// since the last scan that was. (It was recorded all the same, and tags edited
/// without a new file time were never read once the database took writes again.)
#[test]
fn a_scan_whose_readings_could_not_be_written_is_not_recorded() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "Song A", "Artist", "Album");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Song A"]);
    let first_scan = library.roots()[0].last_scan_at;
    assert!(first_scan.is_some());
    let modified = fs::metadata(music.join("a.wav"))
        .unwrap()
        .modified()
        .unwrap();
    // (The times are compared in whole seconds.)
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write_tagged_wav(&music.join("a.wav"), 300, "Song Z", "Artist", "Album");
    // (Windows does not tell an edit that kept the time: there the file gets a new one.)
    if cfg!(unix) {
        set_modified(&music.join("a.wav"), modified);
    }

    // The database refuses to change a track for a while.
    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE ON tracks
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Song A"], "the reading was not written");
    assert_eq!(
        library.roots()[0].last_scan_at,
        first_scan,
        "a scan whose readings are not in the library is not recorded"
    );
    database.execute_batch("DROP TRIGGER refuse").unwrap();
    drop(database);

    rescan(&library);
    assert_eq!(titles(&library), ["Song Z"], "the file is read again");
    assert!(library.roots()[0].last_scan_at > first_scan);
}

/// A title that an earlier version made Korean by mistake (a Western word in Latin-1
/// with two accented letters in a row, kept as "CORA플O") is put right without the
/// file changing: the first whole scan by the rules of now reads every song again,
/// once (an earlier version kept neither the separate names in a tag nor composers).
/// What really is such a word ("MC몽") is read the same again, and none after that.
#[test]
fn text_an_earlier_version_made_korean_by_mistake_is_read_again_once() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "CORAÇÃO", "Artist", "Album");
    write_tagged_wav(&music.join("b.wav"), 300, "MC몽", "Artist", "Album");
    write_tagged_wav(&music.join("c.wav"), 300, "Plain", "Artist", "Album");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["CORAÇÃO", "MC몽", "Plain"]);
    drop(library);
    assert!(
        as_an_earlier_version_left_it(&env) > 0,
        "the rules the library was read by are written down"
    );

    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["CORAÇÃO", "MC몽", "Plain"]);
    assert_eq!(
        library.debug_tag_reads(),
        3,
        "every song, by the rules of now"
    );
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 3, "once");
    assert_eq!(titles(&library), ["CORAÇÃO", "MC몽", "Plain"]);
    // Nor by the next run.
    drop(library);
    let library = env.open();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 0, "once for all");
}

/// How far the reading of every song has come is written down while the scan is under
/// way: an app that is ended in the middle does not begin again with the first song.
#[test]
fn songs_that_were_read_again_are_not_read_again_after_an_interrupted_scan() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "CORAÇÃO", "Artist", "Album");
    write_tagged_wav(&music.join("b.wav"), 300, "Plain", "Artist", "Album");
    let (library, _) = env.open_scanned();
    drop(library);
    as_an_earlier_version_left_it(&env);

    let library = env.open();
    library.debug_set_publish_interval(Duration::ZERO);
    // What another start would find, asked whenever the library tells of a change.
    let database = env.paths().data_dir.join("library.db");
    let still_owed = move || -> Vec<i64> {
        let list: String = rusqlite::Connection::open(&database)
            .and_then(|db| {
                db.query_row(
                    "SELECT value FROM kv WHERE key = 'text_rules_owed'",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("the list is kept");
        serde_json::from_str(&list).expect("a list of songs")
    };
    assert_eq!(still_owed().len(), 2);
    let least = Arc::new(std::sync::Mutex::new(usize::MAX));
    let (weak, seen) = (Arc::downgrade(&library), least.clone());
    library.set_notifier(Box::new(move || {
        if weak.upgrade().is_some_and(|l| l.scan_status().running) {
            let mut least = seen.lock().unwrap();
            *least = (*least).min(still_owed().len());
        }
    }));
    rescan(&library);
    assert_eq!(*least.lock().unwrap(), 0, "before the scan was over");
}

/// An album that is another one after a scan (its songs have new tags, or they name no
/// album artist and their folder has another name) is told with the one it is now, so
/// that what is kept under it, a pin, can follow. Once, and with all of its songs gone
/// to others: an album that a song left is the one it was.
#[test]
fn an_album_that_a_scan_finds_to_be_another_is_told() {
    let env = TestEnv::new();
    let music = env.music();
    let write = |file: &str, millis: u32, title: &str, album: &str| {
        write_tagged_wav(&music.join(file), millis, title, "Band", album);
    };
    write("one/a.wav", 300, "A", "First");
    write("one/b.wav", 310, "B", "First");
    write("one/c.wav", 320, "C", "First");
    write("two/d.wav", 330, "D", "Second");
    write("two/e.wav", 340, "E", "Second");
    let (library, _) = env.open_scanned();
    let key = |title: &str| by_title(&library, title).album_key;
    let (first, second) = (key("A"), key("D"));
    assert_eq!(albums_gone(&library), [], "albums that came are none");

    // Two of the first album's songs go to another: it is still there with the third.
    write("one/a.wav", 302, "A", "First (Remastered)");
    write("one/b.wav", 312, "B", "First (Remastered)");
    rescan(&library);
    assert_ne!(key("A"), first);
    assert_eq!(albums_gone(&library), []);

    // The third goes elsewhere: the album is where it went, not where songs had gone
    // some scans ago.
    write("one/c.wav", 322, "C", "Leftovers");
    // And the folder of the second is called something else.
    move_to(music.join("two"), music.join("two (1999)"));
    rescan(&library);
    assert_ne!(key("D"), second);
    let mut told = albums_gone(&library);
    told.sort_unstable();
    let mut expected = [(first, key("C")), (second, key("D"))];
    expected.sort_unstable();
    assert_eq!(told, expected);
    rescan(&library);
    assert_eq!(albums_gone(&library), [], "once");
}

/// Makes the library (closed) what the version before left: the title "CORAÇÃO" as
/// that one read it, and no word of the rules the library's text was read by. Gives
/// the number of such words that were there.
fn as_an_earlier_version_left_it(env: &TestEnv) -> usize {
    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    assert_eq!(
        database
            .execute(
                "UPDATE tracks SET title = 'CORA플O' WHERE title = 'CORAÇÃO'",
                []
            )
            .unwrap(),
        1
    );
    database
        .execute("DELETE FROM kv WHERE key LIKE 'text_rules%'", [])
        .unwrap()
}

/// The same for a file opened by itself: its title is put right by the next check of
/// such files, once. (Those were read again only when the file changed.)
#[test]
fn text_made_korean_by_mistake_is_read_again_in_a_file_opened_by_itself() {
    let env = TestEnv::new();
    let downloads = env.dir.path().join("downloads");
    write_tagged_wav(&downloads.join("a.wav"), 300, "CORAÇÃO", "Artist", "Album");
    write_tagged_wav(&downloads.join("c.wav"), 300, "Plain", "Artist", "Album");
    write_tagged_wav(
        &downloads.join("Live.wav"),
        4000,
        "Whole",
        "Artist",
        "Album",
    );
    fs::write(
        downloads.join("Live.cue"),
        "FILE \"Live.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"CORAÇÃO\"\n    INDEX 01 00:00:00\n  \
         TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    let library = env.open();
    let opened = library.import_files(&[
        downloads.join("a.wav"),
        downloads.join("c.wav"),
        downloads.join("Live.cue/01"),
    ]);
    assert_eq!(opened.len(), 3);
    drop(library);
    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    database
        .execute(
            "UPDATE tracks SET title = 'CORA플O' WHERE path LIKE '%Live.cue%'",
            [],
        )
        .unwrap();
    drop(database);
    as_an_earlier_version_left_it(&env);

    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["CORAÇÃO", "CORAÇÃO", "Plain"]);
    let reads = library.debug_tag_reads();
    assert_eq!(reads, 3, "the two files, and the sheet's file");
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "once");
}

/// A song that could not be looked at when the rules for old text changed (it lies
/// behind a link whose drive was away) is still read again when it can be, in that
/// run or a later one. (The folder's first whole scan by the new rules wrote down
/// that its songs were read by them, and that one never was.)
#[test]
fn text_made_korean_by_mistake_is_read_again_when_its_drive_is_back() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("here.wav"), 300, "Here", "Artist", "Album");
    let external = env.dir.path().join("external");
    let away = env.dir.path().join("away");
    write_tagged_wav(&external.join("far.wav"), 320, "CORAÇÃO", "Artist", "Album");
    link_to_folder(&external, music.join("ext"));
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["CORAÇÃO", "Here"]);
    drop(library);
    as_an_earlier_version_left_it(&env);

    move_to(&external, &away);
    let library = env.open();
    rescan(&library);
    rescan(&library);
    assert_eq!(titles(&library), ["CORA플O", "Here"], "away: as it was");
    // The app is closed and opened before the drive is back.
    drop(library);
    let library = env.open();
    rescan(&library);
    move_to(&away, &external);
    rescan(&library);
    assert_eq!(titles(&library), ["CORAÇÃO", "Here"]);
    assert_eq!(library.debug_tag_reads(), 1);
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 1, "once");
}

/// Nor is such a song given up when what was read of it could not be written, or
/// when the list of the songs still to be read cannot be read itself: then all are
/// read again.
#[test]
fn text_made_korean_by_mistake_is_read_again_until_it_is_in_the_library() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "CORAÇÃO", "Artist", "Album");
    let (library, _) = env.open_scanned();
    drop(library);
    as_an_earlier_version_left_it(&env);

    // The database refuses to change a track for a while.
    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE ON tracks
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["CORA플O"], "not written");
    database.execute_batch("DROP TRIGGER refuse").unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["CORAÇÃO"], "read again, and written");
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "and not again");
    drop(library);

    // A song is still to be read (as if its reading had not been written), and the
    // list that says so is damaged.
    database
        .execute("UPDATE tracks SET title = 'CORA플O'", [])
        .unwrap();
    let damaged = database
        .execute(
            "UPDATE kv SET value = '[1, ' WHERE key = 'text_rules_owed'",
            [],
        )
        .unwrap();
    assert_eq!(damaged, 1, "the list is kept");
    drop(database);
    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["CORAÇÃO"]);
}

/// Such an edit made while a scan is under way, after the scan has looked at the
/// file, is found by the next scan: a scan is recorded as of when it began. (It was
/// recorded as of when it ended, and whatever changed between the look at a file and
/// the end of the scan, minutes for a large library, was taken for seen.)
/// (Not on Windows: see `a_rescan_reads_tags_edited_without_a_new_file_time`.)
#[cfg(unix)]
#[test]
fn a_rescan_reads_tags_edited_while_the_scan_before_was_under_way() {
    let env = TestEnv::new();
    let music = env.music();
    let song = music.join("a.wav");
    write_tagged_wav(&song, 300, "Song A", "Artist", "Album");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Song A"]);
    let modified = fs::metadata(&song).unwrap().modified().unwrap();

    // A scan that takes a while: it has a new file to take in, and is held up where
    // it writes what it read (another connection has the database), as a long scan
    // is by all the files it has still to read.
    write_tagged_wav(&music.join("b.wav"), 320, "Song B", "Artist", "Album");
    let reads = library.debug_tag_reads();
    let other = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    // (Not before the scan thread has made the print of the first scan's file, which
    // it does once that scan is done: held up there, it would not come to this scan.)
    wait_until("the print of the first file", TIMEOUT, || {
        other
            .query_row("SELECT COUNT(*) FROM prints", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
            == 1
    });
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    library.rescan();
    // It has read the new file, so it has been past the first one.
    wait_until("the scan to read the new file", TIMEOUT, || {
        library.debug_tag_reads() > reads
    });
    // (The times are compared in whole seconds.)
    std::thread::sleep(Duration::from_millis(1100));
    write_tagged_wav(&song, 300, "Song Z", "Artist", "Album");
    set_modified(&song, modified);
    assert!(library.scan_status().running, "the scan is still under way");
    other.execute_batch("ROLLBACK").unwrap();
    wait_scan(&library);
    assert_eq!(
        titles(&library),
        ["Song A", "Song B"],
        "that scan had looked at the file before"
    );

    rescan(&library);
    assert_eq!(titles(&library), ["Song B", "Song Z"]);
}

/// A file that changed after the last whole scan and was read since (by a scan of its
/// folder alone, as the watcher asks for, or opened by hand) is not read once more by
/// the next whole scan: on the disk it is as the library read it. One that was edited
/// after that reading, its time kept, is. (All of them were read again, for having
/// changed since the last whole scan, whenever a second or more lay between: always,
/// but in a test.)
/// (Not on Windows: see `a_rescan_reads_tags_edited_without_a_new_file_time`.)
#[cfg(unix)]
#[test]
fn a_whole_scan_does_not_read_again_what_was_read_since_the_one_before() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "Song A", "Artist", "Album");
    let (library, _) = env.open_scanned();
    // (The times are compared in whole seconds.)
    std::thread::sleep(Duration::from_millis(1100));

    // A file changes and another comes: the watcher has their folder scanned alone.
    write_tagged_wav(&music.join("a.wav"), 400, "Song A2", "Artist", "Album");
    write_tagged_wav(&music.join("b.wav"), 320, "Song B", "Artist", "Album");
    library.debug_rescan_dirs(std::slice::from_ref(&music));
    wait_scan(&library);
    // A third is opened by hand.
    write_tagged_wav(&music.join("c.wav"), 340, "Song C", "Artist", "Album");
    assert_eq!(library.import_files(&[music.join("c.wav")]).len(), 1);
    assert_eq!(titles(&library), ["Song A2", "Song B", "Song C"]);
    // And one of them is given other tags after it was read, its time put back.
    let edited = music.join("b.wav");
    let modified = fs::metadata(&edited).unwrap().modified().unwrap();
    write_tagged_wav(&edited, 320, "Song Q", "Artist", "Album");
    set_modified(&edited, modified);

    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(titles(&library), ["Song A2", "Song C", "Song Q"]);
    assert_eq!(
        library.debug_tag_reads(),
        reads + 1,
        "the edited file alone is read again"
    );
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads + 1);
}

#[test]
fn symlinks_are_followed_and_loops_terminate() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/inside.wav"), 300, "Inside", "A", "B");
    let external = env.dir.path().join("external-drive");
    write_tagged_wav(
        &external.join("album/outside.wav"),
        300,
        "Outside",
        "A",
        "B",
    );
    // A link to a directory outside the folder, a link back to an ancestor (a loop), a
    // link to itself, and a dangling link.
    link_to_folder(&external, music.join("linked"));
    link_to_folder(&music, music.join("a/loop"));
    link_to_folder(music.join("self"), music.join("self"));
    link_to_folder(env.dir.path().join("nowhere"), music.join("dangling"));

    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Inside", "Outside"]);
    let outside = by_title(&library, "Outside");
    assert_eq!(outside.path, music.join("linked/album/outside.wav"));

    // The link's target disappears (drive unplugged): although nothing refers to the
    // track, it is kept as unavailable rather than removed.
    let unplugged = env.dir.path().join("external-unplugged");
    move_to(&external, &unplugged);
    rescan(&library);
    assert_eq!(titles(&library), ["Inside", "Outside"]);
    assert!(!library.track(outside.id).unwrap().available);
    assert!(by_title(&library, "Inside").available);

    move_to(&unplugged, &external);
    rescan(&library);
    assert!(library.track(outside.id).unwrap().available);
}

#[test]
fn broken_files_do_not_abort_the_scan() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("good.wav"), 300, "Good", "A", "B");
    let mut bad = 0;
    for seed in 1..=6u64 {
        fs::write(music.join(format!("noise-{seed}.mp3")), noise(20_000, seed)).unwrap();
        bad += 1;
    }
    fs::write(music.join("noise.flac"), noise(5_000, 99)).unwrap();
    fs::write(music.join("noise.m4a"), noise(5_000, 98)).unwrap();
    fs::write(music.join("noise.ogg"), noise(5_000, 97)).unwrap();
    fs::write(music.join("noise.wav"), noise(5_000, 96)).unwrap();
    fs::write(music.join("noise.aiff"), noise(5_000, 95)).unwrap();
    fs::write(music.join("empty.flac"), b"").unwrap();
    fs::write(
        music.join("text.m4a"),
        "이것은 오디오가 아닙니다\n".repeat(50),
    )
    .unwrap();
    // A WAV header that promises far more data than the file has, and a FLAC marker
    // followed by garbage.
    fs::write(music.join("truncated.wav"), b"RIFF\xff\xff\xff\x7fWAVEfmt ").unwrap();
    let mut fake_flac = b"fLaC".to_vec();
    fake_flac.extend(noise(3_000, 5));
    fs::write(music.join("fake.flac"), fake_flac).unwrap();
    bad += 9;

    let (library, _) = env.open_scanned();
    let status = library.scan_status();
    assert!(!status.running);
    assert_eq!(
        titles(&library),
        ["Good"],
        "only the valid file may be added"
    );
    assert_eq!(status.files_found, bad + 1);
    assert_eq!(status.files_done, bad + 1);
    assert_eq!(status.tracks_added, 1);
    assert_eq!(status.errors + status.unsupported, bad);

    // The library keeps working afterwards, and unchanged bad files are still counted
    // but not read again.
    let reads = library.debug_tag_reads();
    assert_eq!(reads, bad + 1);
    write_tagged_wav(&music.join("later.wav"), 300, "Later", "A", "B");
    rescan(&library);
    assert_eq!(titles(&library), ["Good", "Later"]);
    assert_eq!(library.debug_tag_reads(), reads + 1);
    let status = library.scan_status();
    assert_eq!(status.errors + status.unsupported, bad);
    assert_eq!(status.files_done, status.files_found);
}

#[test]
fn artwork_is_cached_and_regenerated() {
    if !ffmpeg_or_skip("artwork_is_cached_and_regenerated") {
        return;
    }
    let env = TestEnv::new();
    let music = env.music();
    let cover = env.dir.path().join("cover-source.png");
    write_png(&cover, 900, 600);
    ffmpeg_audio(
        &music.join("album/embedded.flac"),
        &["-c:a", "flac"],
        &[("title", "Embedded FLAC"), ("album", "Art")],
        Some(&cover),
    );
    ffmpeg_audio(
        &music.join("album/embedded.mp3"),
        &["-c:a", "libmp3lame", "-id3v2_version", "3"],
        &[("title", "Embedded MP3"), ("album", "Art")],
        Some(&cover),
    );
    // No embedded picture, but an image file in the folder (name matched ignoring case).
    write_tagged_wav(
        &music.join("folder/plain.wav"),
        300,
        "Folder Art",
        "A",
        "Folder",
    );
    write_png(&music.join("folder/Cover.PNG"), 300, 300);
    write_tagged_wav(&music.join("bare/none.wav"), 300, "No Art", "A", "Bare");
    // An unreadable "cover" must simply mean "no artwork".
    write_tagged_wav(
        &music.join("broken/x.wav"),
        300,
        "Broken Art",
        "A",
        "Broken",
    );
    fs::write(music.join("broken/cover.jpg"), noise(2_000, 3)).unwrap();

    // An embedded "picture" that is not an image: the track is added without artwork.
    let garbage = music.join("garbage/embedded.mp3");
    ffmpeg_audio(
        &garbage,
        &["-c:a", "libmp3lame"],
        &[("title", "Garbage Art"), ("album", "Garbage")],
        None,
    );
    {
        use lofty::config::WriteOptions;
        use lofty::file::{AudioFile, TaggedFileExt};
        use lofty::picture::{MimeType, Picture, PictureType};
        let mut tagged = lofty::read_from_path(&garbage).unwrap();
        let picture = Picture::unchecked(noise(4_000, 17))
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build();
        tagged.primary_tag_mut().unwrap().push_picture(picture);
        tagged
            .save_to_path(&garbage, WriteOptions::default())
            .unwrap();
    }

    let (library, _) = env.open_scanned();
    assert_eq!(library.scan_status().errors, 0);
    assert_eq!(by_title(&library, "Garbage Art").art_id, None);
    let flac = by_title(&library, "Embedded FLAC");
    let mp3 = by_title(&library, "Embedded MP3");
    let art_id = flac.art_id.clone().expect("embedded cover");
    assert_eq!(art_id.len(), 16);
    assert!(art_id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        mp3.art_id.as_deref(),
        Some(art_id.as_str()),
        "same image, one cache entry"
    );
    let path = library.art_path(&art_id);
    assert!(path.is_file());
    assert!(path.starts_with(env.paths().cache_dir.join("art").join(&art_id[..2])));

    // Cached at no more than 600 px, decoded at whatever size the UI asks for.
    let full = library.load_art_rgba(&art_id, 2000).unwrap();
    assert_eq!((full.width, full.height), (600, 400));
    let thumb = library.load_art_rgba(&art_id, 96).unwrap();
    assert_eq!((thumb.width, thumb.height), (96, 64));
    assert_eq!(thumb.rgba.len(), 96 * 64 * 4);

    let folder = by_title(&library, "Folder Art");
    let folder_art = folder.art_id.clone().expect("folder image");
    assert_ne!(folder_art, art_id);
    let image = library.load_art_rgba(&folder_art, 600).unwrap();
    assert_eq!((image.width, image.height), (300, 300));
    assert_eq!(by_title(&library, "No Art").art_id, None);
    assert_eq!(by_title(&library, "Broken Art").art_id, None);

    // The album carries the artwork of its tracks.
    let snapshot = library.snapshot();
    let album = &snapshot.albums()[snapshot.album_index(flac.album_key).unwrap() as usize];
    assert_eq!(album.art_id.as_deref(), Some(art_id.as_str()));

    // Evicted cache file: the load reports "nothing" now, regenerates in the
    // background and notifies; afterwards the image is back under the same id.
    let notified = Arc::new(AtomicUsize::new(0));
    {
        let notified = Arc::clone(&notified);
        library.set_notifier(Box::new(move || {
            notified.fetch_add(1, Ordering::Relaxed);
        }));
    }
    fs::remove_file(&path).unwrap();
    assert!(library.load_art_rgba(&art_id, 96).is_none());
    wait_until("artwork regeneration", TIMEOUT, || path.is_file());
    wait_until("regeneration notification", TIMEOUT, || {
        notified.load(Ordering::Relaxed) > 0
    });
    assert!(library.load_art_rgba(&art_id, 96).is_some());
    // Unknown ids are harmless.
    assert!(library.load_art_rgba("ffffffffffffffff", 96).is_none());
    assert!(library.load_art_rgba("../../../etc/passwd", 96).is_none());

    // A cover image that later appears next to files with embedded pictures does not
    // replace their artwork, and does not cause them to be read again.
    let reads = library.debug_tag_reads();
    write_png(&music.join("album/cover.png"), 50, 50);
    rescan(&library);
    assert_eq!(
        by_title(&library, "Embedded FLAC").art_id.as_deref(),
        Some(art_id.as_str())
    );
    assert_eq!(
        by_title(&library, "Embedded MP3").art_id.as_deref(),
        Some(art_id.as_str())
    );
    assert_eq!(library.debug_tag_reads(), reads);
}

#[test]
fn remove_folder_only_touches_the_database() {
    let env = TestEnv::new();
    let music = env.music();
    for i in 0..5 {
        write_tagged_wav(
            &music.join(format!("t{i}.wav")),
            200 + i * 10,
            &format!("T{i}"),
            "A",
            "B",
        );
    }
    let loose_dir = env.dir.path().join("loose");
    write_tagged_wav(&loose_dir.join("single.wav"), 300, "Single", "A", "B");
    let (library, root) = env.open_scanned();
    let loose = library.import_files(&[loose_dir.join("single.wav")]);
    assert_eq!(loose.len(), 1);
    let first = by_title(&library, "T0");
    let playlist = library.create_playlist("p").unwrap();
    library
        .add_to_playlist(playlist, &[first.id, loose[0]])
        .unwrap();
    assert!(library.save_session(
        Some(&[(1, first.id), (2, loose[0])][..]),
        &[("test_session", "{}")]
    ));
    assert_eq!(library.snapshot().len(), 6);

    assert!(matches!(
        library.remove_folder(root + 100),
        Err(LibraryError::NotFound)
    ));
    library.remove_folder(root).unwrap();
    assert!(library.roots().is_empty());
    assert_eq!(titles(&library), ["Single"]);
    assert!(library.track(first.id).is_none());
    // References to the removed tracks are gone, others stay.
    let items = library.playlist_items(playlist);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].track_id, loose[0]);
    assert_eq!(library.load_queue(), [(2, loose[0])]);
    // Every file is still on disk.
    for i in 0..5 {
        assert!(music.join(format!("t{i}.wav")).is_file());
    }

    // Persisted, and the folder can be added again.
    drop(library);
    let library = env.open();
    assert!(library.roots().is_empty());
    assert_eq!(library.snapshot().len(), 1);
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 6);
}

#[test]
fn removing_a_folder_cancels_its_scan() {
    let env = TestEnv::new();
    let music = env.music();
    for i in 0..400 {
        write_wav(&music.join(format!("d{}/t{i}.wav", i % 20)), 100, &[]);
    }
    let library = env.open();
    let root = library.add_folder(&music).unwrap();
    // Remove it while the scan is (most likely) still running.
    library.remove_folder(root).unwrap();
    wait_scan(&library);
    assert!(library.roots().is_empty());
    assert!(
        library.snapshot().is_empty(),
        "no track of a removed folder may remain"
    );
    drop(library);
    let library = env.open();
    assert!(library.snapshot().is_empty());
    assert!(library.roots().is_empty());
    assert_eq!(fs::read_dir(music.join("d0")).unwrap().count(), 20);
}

#[test]
fn shutdown_interrupts_a_scan_and_the_next_start_completes_it() {
    let env = TestEnv::new();
    let music = env.music();
    const FILES: usize = 600;
    for i in 0..FILES {
        write_wav(&music.join(format!("d{}/t{i}.wav", i % 20)), 100, &[]);
    }
    let library = env.open();
    library.add_folder(&music).unwrap();
    let started = std::time::Instant::now();
    library.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "shutdown must not wait for the whole scan"
    );
    assert!(!library.scan_status().running);
    let partial = library.snapshot().len();
    assert!(partial <= FILES);
    // After shutdown nothing scans any more, but reading still works.
    library.rescan();
    assert!(!library.scan_status().running);
    drop(library);

    // Whatever was committed is intact; the next start picks up the rest and reads
    // only the files that are not in the database yet.
    let library = env.open();
    assert!(library.snapshot().len() <= FILES);
    let already = library.snapshot().len() as u64;
    rescan(&library);
    assert_eq!(library.snapshot().len(), FILES);
    assert_eq!(library.debug_tag_reads(), FILES as u64 - already);
}

#[test]
fn folders_cannot_overlap() {
    let env = TestEnv::new();
    let music = env.music();
    fs::create_dir_all(music.join("sub/deeper")).unwrap();
    let library = env.open();
    library.add_folder(&music.join("sub")).unwrap();

    assert!(matches!(
        library.add_folder(&music.join("sub")),
        Err(LibraryError::AlreadyAdded)
    ));
    assert!(matches!(
        library.add_folder(&music.join("sub/")),
        Err(LibraryError::AlreadyAdded)
    ));
    match library.add_folder(&music.join("sub/deeper")) {
        Err(LibraryError::InsideExistingFolder(existing)) => {
            assert_eq!(existing, music.join("sub"))
        }
        other => panic!("unexpected: {other:?}"),
    }
    match library.add_folder(&music) {
        Err(LibraryError::ContainsExistingFolder(existing)) => {
            assert_eq!(existing, music.join("sub"));
        }
        other => panic!("unexpected: {other:?}"),
    }
    // So is the path the system resolves it to (another one wherever the temporary
    // directory is reached through a link, as on macOS, or by a short name, and on
    // Windows in the verbatim form).
    assert!(matches!(
        library.add_folder(&fs::canonicalize(music.join("sub")).unwrap()),
        Err(LibraryError::AlreadyAdded)
    ));
    // Reaching an existing folder through a symbolic link is the same folder.
    let alias = env.dir.path().join("alias");
    link_to_folder(music.join("sub"), &alias);
    assert!(matches!(
        library.add_folder(&alias),
        Err(LibraryError::AlreadyAdded)
    ));

    assert!(matches!(
        library.add_folder(&env.dir.path().join("does-not-exist")),
        Err(LibraryError::NotADirectory)
    ));
    let file = env.dir.path().join("file.txt");
    fs::write(&file, b"x").unwrap();
    assert!(matches!(
        library.add_folder(&file),
        Err(LibraryError::NotADirectory)
    ));
    assert_eq!(library.roots().len(), 1);
    // Errors are displayable for the UI.
    assert!(!LibraryError::AlreadyAdded.to_string().is_empty());
}

#[test]
fn imported_files_are_reused_and_adopted_by_folders() {
    let env = TestEnv::new();
    let music = env.music();
    let a = music.join("a.wav");
    let b = music.join("sub/b.wav");
    write_tagged_wav(&a, 300, "A", "Artist", "Album");
    write_tagged_wav(&b, 400, "B", "Artist", "Album");
    let not_audio = music.join("readme.txt");
    fs::write(&not_audio, b"text").unwrap();
    let broken = music.join("broken.mp3");
    fs::write(&broken, noise(3000, 11)).unwrap();

    let library = env.open();
    let ids = library.import_files(&[
        b.clone(),
        not_audio.clone(),
        music.join("missing.wav"),
        broken.clone(),
        a.clone(),
    ]);
    assert_eq!(ids.len(), 2, "unreadable and unsupported files are skipped");
    let (id_b, id_a) = (ids[0], ids[1]);
    assert_eq!(library.track(id_b).unwrap().title, "B");
    assert_eq!(library.track(id_a).unwrap().title, "A");
    assert_eq!(library.track(id_a).unwrap().root_id, None);
    assert_eq!(library.snapshot().len(), 2);
    assert_eq!(library.debug_tag_reads(), 3); // a, b and the broken file

    // Importing again returns the same rows without reading the files.
    assert_eq!(library.import_files(&[a.clone(), b.clone()]), [id_a, id_b]);
    assert_eq!(library.debug_tag_reads(), 3);
    library.record_play(id_a);

    // Adding the folder that contains them adopts the existing rows.
    let root = library.add_folder(&music).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 2);
    let adopted = library.track(id_a).unwrap();
    assert_eq!(adopted.root_id, Some(root));
    assert_eq!(adopted.play_count, 1);
    assert_eq!(library.track(id_b).unwrap().root_id, Some(root));
    assert_eq!(library.roots()[0].track_count, 2);

    // remove_tracks is database-only.
    library.remove_tracks(&[id_a]).unwrap();
    assert!(library.track(id_a).is_none());
    assert!(a.is_file());
    assert_eq!(library.snapshot().len(), 1);
}

#[test]
fn loose_files_are_rechecked_on_rescan() {
    let env = TestEnv::new();
    let dir = env.dir.path().join("downloads");
    let kept = dir.join("kept.wav");
    let gone = dir.join("gone.wav");
    let edited = dir.join("edited.wav");
    write_tagged_wav(&kept, 300, "Kept", "A", "B");
    write_tagged_wav(&gone, 320, "Gone", "A", "B");
    write_tagged_wav(&edited, 340, "Edited", "A", "B");
    let library = env.open();
    let ids = library.import_files(&[kept.clone(), gone.clone(), edited.clone()]);
    assert_eq!(ids.len(), 3);
    library.set_favorite(&[ids[0]], true).unwrap();

    fs::remove_file(&kept).unwrap();
    fs::remove_file(&gone).unwrap();
    write_tagged_wav(&edited, 600, "Edited Again", "A", "B");
    rescan(&library);
    // Favourite: kept but unavailable. Unreferenced: removed. Changed: re-read.
    assert!(!library.track(ids[0]).unwrap().available);
    assert!(library.track(ids[1]).is_none());
    let edited_track = library.track(ids[2]).unwrap();
    assert_eq!(edited_track.title, "Edited Again");
    assert_eq!(edited_track.duration_ms, 600);
}

/// A file opened by itself that lay at the top of a drive: when the drive goes and
/// leaves its mount point behind, the file's folder is there and lists nothing. That
/// shows as little as a folder that is gone: the song is kept as unavailable, and is
/// back with the drive. Only a file missing from a folder that still lists something
/// is taken as deleted. (The song was removed, with all that was done with it.)
#[test]
fn a_file_opened_by_itself_is_kept_while_its_folder_lists_nothing() {
    let env = TestEnv::new();
    let drive = env.dir.path().join("drive");
    let downloads = env.dir.path().join("downloads");
    write_tagged_wav(&drive.join("song.wav"), 300, "Song", "A", "B");
    write_tagged_wav(&drive.join("Album.wav"), 4000, "Whole", "A", "B");
    fs::write(
        drive.join("Album.cue"),
        "FILE \"Album.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n  \
         TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    write_tagged_wav(&downloads.join("deleted.wav"), 310, "Deleted", "A", "B");
    write_tagged_wav(&downloads.join("other.wav"), 320, "Other", "A", "B");
    let library = env.open();
    let ids = library.import_files(&[
        drive.join("song.wav"),
        drive.join("Album.cue/02"),
        downloads.join("deleted.wav"),
        downloads.join("other.wav"),
    ]);
    assert_eq!(ids.len(), 4);
    assert_eq!(titles(&library), ["Deleted", "Other", "Second", "Song"]);

    // The drive goes: its mount point stays, empty.
    let away = env.dir.path().join("away");
    move_to(&drive, &away);
    fs::create_dir(&drive).unwrap();
    fs::remove_file(downloads.join("deleted.wav")).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Other", "Second", "Song"]);
    assert!(
        library.track(ids[0]).is_some_and(|t| !t.available),
        "an empty folder shows nothing: the song is kept"
    );
    assert!(
        library.track(ids[1]).is_some_and(|t| !t.available),
        "so is a sheet's track"
    );
    assert!(library.track(ids[2]).is_none(), "deleted where files are");

    // The drive is back.
    fs::remove_dir(&drive).unwrap();
    move_to(&away, &drive);
    rescan(&library);
    assert!(library.track(ids[0]).is_some_and(|t| t.available));
    assert!(library.track(ids[1]).is_some_and(|t| t.available));
}

#[test]
fn watcher_picks_up_changes_and_folder_availability() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("first/initial.wav"), 300, "Initial", "A", "B");
    let (library, _) = env.open_scanned();
    library.start_watching();
    library.start_watching(); // idempotent
    // Give the event stream a moment to start before changing anything.
    std::thread::sleep(Duration::from_millis(1500));
    let reads = library.debug_tag_reads();

    // A new file in a new directory.
    write_tagged_wav(&music.join("new/fresh.wav"), 350, "Fresh", "A", "B");
    wait_until("new file to appear", TIMEOUT, || {
        library.snapshot().search("fresh").len() == 1
    });
    let fresh = by_title(&library, "Fresh");
    // Only the changed directory was scanned: nothing else was read.
    assert_eq!(library.debug_tag_reads(), reads + 1);

    // Rename: the row is relinked.
    move_to(music.join("new/fresh.wav"), music.join("new/moved.wav"));
    wait_until("rename to be relinked", TIMEOUT, || {
        library
            .track(fresh.id)
            .is_some_and(|t| t.path == music.join("new/moved.wav"))
    });
    assert_eq!(library.snapshot().len(), 2);

    // Delete: the unreferenced row goes away.
    fs::remove_file(music.join("new/moved.wav")).unwrap();
    wait_until("deleted file to be removed", TIMEOUT, || {
        library.track(fresh.id).is_none()
    });
    // (The list that is shown is published a moment after the track is gone.)
    wait_until("the list to be published without it", TIMEOUT, || {
        titles(&library) == ["Initial"]
    });

    // The folder disappears and comes back: noticed by the periodic check.
    let away = env.dir.path().join("music-away");
    move_to(&music, &away);
    wait_until("folder to go offline", TIMEOUT, || {
        !library.roots()[0].online && library.snapshot().tracks.iter().all(|t| !t.available)
    });
    assert_eq!(library.snapshot().len(), 1);
    move_to(&away, &music);
    wait_until("folder to come back", TIMEOUT, || {
        library.roots()[0].online && library.snapshot().tracks.iter().all(|t| t.available)
    });

    // Watching continues after the folder returned.
    write_tagged_wav(&music.join("first/second.wav"), 360, "Second", "A", "B");
    wait_until("file added after reconnect", TIMEOUT, || {
        library.snapshot().search("second").len() == 1
    });
    library.shutdown();
}

#[test]
fn tracks_are_published_while_a_scan_is_still_running() {
    let env = TestEnv::new();
    let music = env.music();
    const FILES: usize = 1500;
    for i in 0..FILES {
        write_wav(&music.join(format!("d{}/t{i:04}.wav", i % 30)), 50, &[]);
    }
    let library = env.open();
    // Publish after every database batch instead of at most every 500 ms, so that the
    // intermediate snapshots are observable however fast the machine is.
    library.debug_set_publish_interval(Duration::ZERO);
    let sizes = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
    {
        let sizes = Arc::clone(&sizes);
        let weak = Arc::downgrade(&library);
        library.set_notifier(Box::new(move || {
            if let Some(library) = weak.upgrade() {
                sizes.lock().unwrap().push(library.snapshot().len());
            }
        }));
    }
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), FILES);
    assert_eq!(library.scan_status().tracks_added, FILES as u64);

    let sizes = sizes.lock().unwrap().clone();
    let partial: Vec<usize> = sizes
        .iter()
        .copied()
        .filter(|&n| n > 0 && n < FILES)
        .collect();
    assert!(
        !partial.is_empty(),
        "tracks must become visible before the scan ends: {sizes:?}"
    );
    assert!(
        sizes.windows(2).all(|pair| pair[0] <= pair[1]),
        "snapshots only grow during an initial scan: {sizes:?}"
    );
    // A track from a partial snapshot is already fully usable.
    let first = library.snapshot().tracks[0].id;
    assert!(library.track(first).is_some_and(|t| t.available));
    library.shutdown();
}

#[test]
fn files_on_disk_are_never_modified() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 300, "A", "Artist", "Album");
    write_tagged_wav(&music.join("b.wav"), 400, "B", "Artist", "Album");
    let snapshot_of = |dir: &Path| -> Vec<(std::path::PathBuf, Vec<u8>, std::time::SystemTime)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                let modified = fs::metadata(&p).unwrap().modified().unwrap();
                (p.clone(), fs::read(&p).unwrap(), modified)
            })
            .collect();
        files.sort();
        files
    };
    let before = snapshot_of(&music);
    let (library, root) = env.open_scanned();
    let ids: Vec<i64> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    library.set_favorite(&ids, true).unwrap();
    library.record_play(ids[0]);
    rescan(&library);
    library.remove_tracks(&ids[..1]).unwrap();
    library.remove_folder(root).unwrap();
    library.shutdown();
    assert_eq!(snapshot_of(&music), before);
}

// ---- regression tests for the data-safety review ------------------------------------

/// Restores directory permissions when dropped, so that a failing test still lets the
/// temporary directory be cleaned up.
#[cfg(unix)]
struct RestorePermissions(Vec<std::path::PathBuf>);

#[cfg(unix)]
impl Drop for RestorePermissions {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        for dir in &self.0 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
}

/// Directories the scan is not let into (a permission, a privacy restriction) are
/// passed by: nothing is concluded about the songs the library has under them, which
/// stay exactly as they are, and the rest of the folder is handled as always. (One
/// such directory made the whole scan count for nothing. With one that is closed for
/// good, as some of the system's own are at the top of every drive, nothing that was
/// deleted ever left the library, and the folder was never recorded as scanned.)
#[cfg(unix)]
#[test]
fn directories_that_may_not_be_read_are_passed_by_and_never_concluded_from() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("open/free.wav"), 300, "Free", "A", "B");
    write_tagged_wav(&music.join("open/doomed.wav"), 310, "Doomed", "A", "B");
    write_tagged_wav(&music.join("locked/inside.wav"), 320, "Inside", "A", "B");
    // A directory outside the folder, reached through a symbolic link.
    let external = env.dir.path().join("external");
    write_tagged_wav(&external.join("album/linked.wav"), 330, "Linked", "A", "B");
    link_to_folder(&external, music.join("link"));

    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Doomed", "Free", "Inside", "Linked"]);
    let first_scan = library.roots()[0].last_scan_at;
    assert!(first_scan.is_some());
    let doomed = by_title(&library, "Doomed").id;
    let ids: Vec<i64> = library
        .snapshot()
        .tracks
        .iter()
        .map(|t| t.id)
        .filter(|id| *id != doomed)
        .collect();

    // Both directories become unreadable (as with a permission or privacy restriction).
    let locked = vec![music.join("locked"), external.clone()];
    let restore = RestorePermissions(locked.clone());
    for dir in &locked {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
    }
    if fs::read_dir(&locked[0]).is_ok() {
        eprintln!("note: test skipped: this user can read directories without permission");
        return;
    }
    // Meanwhile one file elsewhere really is deleted and one is added.
    fs::remove_file(music.join("open/doomed.wav")).unwrap();
    write_tagged_wav(&music.join("open/new.wav"), 340, "New", "A", "B");
    std::thread::sleep(Duration::from_millis(1100)); // scan times have 1 s resolution
    rescan(&library);

    // The deleted file left the library and the new one is in it. The tracks behind
    // the closed directories are as they were: none removed, none marked missing.
    assert_eq!(titles(&library), ["Free", "Inside", "Linked", "New"]);
    for id in &ids {
        assert!(
            library.track(*id).is_some_and(|t| t.available),
            "track {id}"
        );
    }
    // Songs of the library lie where the scan could not look: it is not recorded as
    // one that saw the folder (what changed there since the last one that did is
    // still to be looked for).
    assert_eq!(
        library.roots()[0].last_scan_at,
        first_scan,
        "a scan that could not see all of the library's songs is not recorded"
    );
    // The same holds at the scans after it, and when the individually registered
    // files are checked.
    rescan(&library);
    assert_eq!(titles(&library), ["Free", "Inside", "Linked", "New"]);
    for id in &ids {
        assert!(
            library.track(*id).is_some_and(|t| t.available),
            "track {id}"
        );
    }

    // With the permissions back, a scan sees everything again.
    drop(restore);
    rescan(&library);
    assert_eq!(titles(&library), ["Free", "Inside", "Linked", "New"]);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
    assert!(library.roots()[0].last_scan_at > first_scan);
}

/// Directories that are closed to the scan for good and hold nothing of the library
/// (the system's own at the top of a drive, another app's on a phone), one of them
/// behind a link: the folder is scanned to its end all the same. What was deleted
/// leaves the library, and the scan is recorded. (Neither ever happened.)
#[cfg(unix)]
#[test]
fn closed_directories_with_nothing_of_the_library_do_not_hold_a_scan_up() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("open/free.wav"), 300, "Free", "A", "B");
    write_tagged_wav(&music.join("open/doomed.wav"), 310, "Doomed", "A", "B");
    let system = music.join("System Volume Information");
    fs::create_dir_all(&system).unwrap();
    fs::write(system.join("IndexerVolumeGuid"), b"{}").unwrap();
    let elsewhere = env.dir.path().join("not for us");
    fs::create_dir_all(&elsewhere).unwrap();
    link_to_folder(&elsewhere, music.join("open/link"));
    let locked = vec![system, elsewhere];
    let _restore = RestorePermissions(locked.clone());
    for dir in &locked {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
    }
    if fs::read_dir(&locked[0]).is_ok() {
        eprintln!("note: test skipped: this user can read directories without permission");
        return;
    }

    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Doomed", "Free"]);
    let first_scan = library.roots()[0].last_scan_at;
    assert!(first_scan.is_some(), "the scan is recorded");

    fs::remove_file(music.join("open/doomed.wav")).unwrap();
    std::thread::sleep(Duration::from_millis(1100)); // scan times have 1 s resolution
    rescan(&library);
    assert_eq!(titles(&library), ["Free"], "the deleted file left");
    assert!(by_title(&library, "Free").available);
    assert!(library.roots()[0].last_scan_at > first_scan);
}

/// A music folder that may not be read at all (the system took the permission back):
/// nothing is concluded about any of its songs, which stay as they are, and the scan
/// is not recorded.
#[cfg(unix)]
#[test]
fn a_music_folder_that_may_not_be_read_keeps_its_songs_as_they_are() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "A", "B");
    write_tagged_wav(&music.join("a/two.wav"), 310, "Two", "A", "B");
    let (library, _) = env.open_scanned();
    let first_scan = library.roots()[0].last_scan_at;
    assert!(first_scan.is_some());
    let ids: Vec<i64> = library.snapshot().tracks.iter().map(|t| t.id).collect();

    let restore = RestorePermissions(vec![music.clone()]);
    fs::set_permissions(&music, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&music).is_ok() {
        eprintln!("note: test skipped: this user can read directories without permission");
        return;
    }
    std::thread::sleep(Duration::from_millis(1100)); // scan times have 1 s resolution
    rescan(&library);
    rescan(&library);
    for id in &ids {
        assert!(
            library.track(*id).is_some_and(|t| t.available),
            "track {id}"
        );
    }
    assert_eq!(library.roots()[0].last_scan_at, first_scan);

    drop(restore);
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
    assert!(library.roots()[0].last_scan_at > first_scan);
}

/// Links that lead in a circle (one to itself, two to each other) lead nowhere, too: the
/// folder is scanned to its end, what was deleted leaves the library, and the scan is
/// recorded. (On Windows, which has an error of its own for them, no scan of a folder
/// with such a junction in it came to an end.)
#[test]
fn links_that_lead_in_a_circle_do_not_hold_a_scan_up() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/free.wav"), 300, "Free", "A", "B");
    write_tagged_wav(&music.join("a/doomed.wav"), 310, "Doomed", "A", "B");
    link_to_folder(music.join("a/itself"), music.join("a/itself"));
    link_to_folder(music.join("there"), music.join("back"));
    link_to_folder(music.join("back"), music.join("there"));
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Doomed", "Free"]);
    assert!(library.roots()[0].last_scan_at.is_some(), "recorded");

    fs::remove_file(music.join("a/doomed.wav")).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Free"], "the deleted file left");
}

/// A link that leads through a file ("not a directory": a link whose target was a
/// folder once and has a file on the way now) leads nowhere, like one whose target is
/// gone: the folder is scanned to its end all the same. What was deleted leaves the
/// library, and the scan is recorded. (Such a link made every scan of its folder one
/// that could not be concluded, for as long as the link was there.)
#[test]
fn a_link_that_leads_through_a_file_does_not_hold_a_scan_up() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/free.wav"), 300, "Free", "A", "B");
    write_tagged_wav(&music.join("a/doomed.wav"), 310, "Doomed", "A", "B");
    link_to_folder(music.join("a/free.wav/inside"), music.join("a/through"));
    link_to_folder(music.join("a/free.wav/inside/deeper"), music.join("top"));
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Doomed", "Free"]);
    let first_scan = library.roots()[0].last_scan_at;
    assert!(first_scan.is_some(), "the scan is recorded");

    fs::remove_file(music.join("a/doomed.wav")).unwrap();
    std::thread::sleep(Duration::from_millis(1100)); // scan times have 1 s resolution
    rescan(&library);
    assert_eq!(titles(&library), ["Free"], "the deleted file left");
    assert!(by_title(&library, "Free").available);
    assert!(library.roots()[0].last_scan_at > first_scan);
}

/// A scan that could not read part of the folder (an I/O error: the disk or the share
/// is in trouble) takes in what it finds and concludes nothing from what it does not:
/// no song is removed or marked missing, in the part it could not read or anywhere
/// else, and it is not recorded as a scan that saw the folder. Once the folder can be
/// read again, what was deleted leaves.
#[test]
fn a_scan_that_could_not_read_part_of_the_folder_concludes_nothing() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("open/free.wav"), 300, "Free", "A", "B");
    write_tagged_wav(&music.join("open/doomed.wav"), 310, "Doomed", "A", "B");
    write_tagged_wav(&music.join("open/kept.wav"), 320, "Kept", "A", "B");
    write_tagged_wav(&music.join("broken/inside.wav"), 330, "Inside", "A", "B");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Doomed", "Free", "Inside", "Kept"]);
    library
        .set_favorite(&[by_title(&library, "Kept").id], true)
        .unwrap();
    let first_scan = library.roots()[0].last_scan_at;
    assert!(first_scan.is_some());
    let ids: Vec<i64> = library.snapshot().tracks.iter().map(|t| t.id).collect();

    library.debug_fail_reading(&music.join("broken"), true);
    fs::remove_file(music.join("open/doomed.wav")).unwrap();
    fs::remove_file(music.join("open/kept.wav")).unwrap();
    fs::remove_file(music.join("broken/inside.wav")).unwrap();
    write_tagged_wav(&music.join("open/new.wav"), 340, "New", "A", "B");
    std::thread::sleep(Duration::from_millis(1100)); // scan times have 1 s resolution
    for _ in 0..2 {
        rescan(&library);
        assert_eq!(
            titles(&library),
            ["Doomed", "Free", "Inside", "Kept", "New"],
            "the new file is in, and nothing left"
        );
        for id in &ids {
            assert!(
                library.track(*id).is_some_and(|t| t.available),
                "track {id} is as it was"
            );
        }
        assert_eq!(
            library.roots()[0].last_scan_at,
            first_scan,
            "a scan that did not see all of the folder is not recorded"
        );
    }
    // Nor does a scan of the part alone conclude anything about it.
    library.debug_rescan_dirs(&[music.join("broken")]);
    wait_scan(&library);
    assert!(by_title(&library, "Inside").available);

    library.debug_fail_reading(&music.join("broken"), false);
    rescan(&library);
    assert_eq!(titles(&library), ["Free", "Kept", "New"]);
    assert!(!by_title(&library, "Kept").available, "a favourite is kept");
    assert!(library.roots()[0].last_scan_at > first_scan);
}

#[cfg(unix)]
#[test]
fn unreadable_individually_added_file_is_not_treated_as_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let dir = env.dir.path().join("downloads");
    write_tagged_wav(&dir.join("private/kept.wav"), 300, "Kept", "A", "B");
    write_tagged_wav(&dir.join("gone.wav"), 310, "Gone", "A", "B");
    let library = env.open();
    let ids = library.import_files(&[dir.join("private/kept.wav"), dir.join("gone.wav")]);
    assert_eq!(ids.len(), 2);

    let locked = vec![dir.join("private")];
    let _restore = RestorePermissions(locked.clone());
    fs::set_permissions(&locked[0], fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&locked[0]).is_ok() {
        eprintln!("note: test skipped: this user can read directories without permission");
        return;
    }
    fs::remove_file(dir.join("gone.wav")).unwrap();
    rescan(&library);
    // "Permission denied" is not "deleted": the track stays exactly as it was.
    assert!(library.track(ids[0]).is_some_and(|t| t.available));
    // "Not found" in a folder that still exists is.
    assert!(library.track(ids[1]).is_none());
}

#[test]
fn folder_replaced_by_unrelated_content_does_not_wipe_its_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "A", "B");
    write_tagged_wav(&music.join("a/two.wav"), 310, "Two", "A", "B");
    write_tagged_wav(&music.join("b/three.wav"), 320, "Three", "A", "B");
    let (library, _) = env.open_scanned();
    let ids: Vec<i64> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    assert_eq!(ids.len(), 3);
    let scanned_at = library.roots()[0].last_scan_at;

    // The folder's path now leads somewhere else: a non-empty directory with none of
    // the known files (a stale mount point with leftovers, a recreated folder).
    let real = env.dir.path().join("music-real");
    move_to(&music, &real);
    fs::create_dir_all(music.join("other")).unwrap();
    fs::write(music.join(".DS_Store"), b"finder").unwrap();
    fs::write(
        music.join("readme.txt"),
        b"not the music you are looking for",
    )
    .unwrap();
    write_tagged_wav(&music.join("other/else.wav"), 400, "Else", "X", "Y");
    std::thread::sleep(Duration::from_millis(1100));
    rescan(&library);

    // None of the unreferenced tracks was removed; they are unavailable. What is in
    // the folder now is taken in.
    assert_eq!(titles(&library), ["Else", "One", "Three", "Two"]);
    for id in &ids {
        assert!(
            library.track(*id).is_some_and(|t| !t.available),
            "track {id}"
        );
    }
    assert!(by_title(&library, "Else").available);
    assert_eq!(
        library.roots()[0].last_scan_at,
        scanned_at,
        "a folder without any of its known files is not recorded as scanned"
    );
    // Still nothing is removed on the next scan (and the next start).
    rescan(&library);
    assert_eq!(library.snapshot().len(), 4);
    drop(library);
    let library = env.open();
    rescan(&library);
    assert_eq!(library.snapshot().len(), 4);

    // The original content returns: the same rows are available again, without being
    // read again, and the leftover of the impostor folder is handled normally.
    fs::remove_dir_all(&music).unwrap();
    move_to(&real, &music);
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Three", "Two"]);
    for id in &ids {
        assert!(
            library.track(*id).is_some_and(|t| t.available),
            "track {id}"
        );
    }
    assert_eq!(library.debug_tag_reads(), 0);
}

#[test]
fn deleting_every_file_of_a_watched_subfolder_still_removes_its_tracks() {
    // The guard against wiped folders must not get in the way of an ordinary deletion:
    // other tracks of the folder are still there, so the folder is alive.
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("keep/stay.wav"), 300, "Stay", "A", "B");
    write_tagged_wav(&music.join("album/one.wav"), 310, "One", "A", "B");
    write_tagged_wav(&music.join("album/two.wav"), 320, "Two", "A", "B");
    let (library, _) = env.open_scanned();
    fs::remove_dir_all(music.join("album")).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Stay"]);
}

#[test]
fn importing_another_spelling_of_a_known_file_reuses_its_row() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Album/Song.wav"), 300, "Song", "A", "B");
    let (library, root) = env.open_scanned();
    let song = by_title(&library, "Song");
    assert_eq!(library.debug_tag_reads(), 1);

    // Through the fully resolved path (differs from the folder's spelling wherever a
    // parent directory is a symbolic link, as the temporary directory is on macOS, and
    // on Windows, which gives the verbatim form).
    let resolved = fs::canonicalize(music.join("Album/Song.wav")).unwrap();
    assert_eq!(library.import_files(&[resolved]), [song.id]);
    // Through a different letter case, where the volume ignores case.
    let shouting = music.join("ALBUM/SONG.WAV");
    if shouting.exists() {
        assert_eq!(library.import_files(&[shouting]), [song.id]);
    } else {
        eprintln!("note: letter-case part skipped: the volume is case-sensitive");
    }
    assert_eq!(
        library.snapshot().len(),
        1,
        "no second row for the same file"
    );
    assert_eq!(
        library.debug_tag_reads(),
        1,
        "and the file was not read again"
    );
    rescan(&library);
    assert_eq!(library.snapshot().len(), 1);
    assert!(library.track(song.id).unwrap().available);

    // A file that is new to the library, named by its resolved path: it is stored under
    // the folder's own spelling, so the scan recognises it instead of adding it again.
    write_tagged_wav(&music.join("Album/Second.wav"), 310, "Second", "A", "B");
    let resolved = fs::canonicalize(music.join("Album/Second.wav")).unwrap();
    let ids = library.import_files(&[resolved]);
    assert_eq!(ids.len(), 1);
    let second = library.track(ids[0]).unwrap();
    assert_eq!(second.path, music.join("Album/Second.wav"));
    assert_eq!(second.root_id, Some(root));
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(library.snapshot().len(), 2);
    assert_eq!(library.debug_tag_reads(), reads);
    assert!(library.track(ids[0]).unwrap().available);
}

/// The same for a file that is reached through a symbolic link.
#[test]
fn importing_a_known_file_through_a_link_reuses_its_row() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Album/Song.wav"), 300, "Song", "A", "B");
    let (library, root) = env.open_scanned();
    let song = by_title(&library, "Song");
    let alias = env.dir.path().join("alias");
    link_to_folder(music.join("Album"), &alias);
    assert_eq!(library.import_files(&[alias.join("Song.wav")]), [song.id]);
    assert_eq!(library.snapshot().len(), 1);
    assert_eq!(library.debug_tag_reads(), 1, "not read again");

    // A file that is new to the library, named through the alias.
    write_tagged_wav(&music.join("Album/Second.wav"), 310, "Second", "A", "B");
    let ids = library.import_files(&[alias.join("Second.wav")]);
    assert_eq!(ids.len(), 1);
    let second = library.track(ids[0]).unwrap();
    assert_eq!(second.path, music.join("Album/Second.wav"));
    assert_eq!(second.root_id, Some(root));
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(library.snapshot().len(), 2);
    assert_eq!(library.debug_tag_reads(), reads);
    assert!(library.track(ids[0]).unwrap().available);

    // A file the scanner reached through a link inside the folder, imported by its
    // real location.
    let external = env.dir.path().join("external");
    write_tagged_wav(&external.join("far.wav"), 320, "Far", "A", "B");
    link_to_folder(&external, music.join("ext"));
    rescan(&library);
    let far = by_title(&library, "Far");
    assert_eq!(far.path, music.join("ext/far.wav"));
    assert_eq!(library.import_files(&[external.join("far.wav")]), [far.id]);
    assert_eq!(library.snapshot().len(), 3);
}

#[test]
fn file_in_a_hidden_directory_of_a_music_folder_stays_an_individual_file() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("visible.wav"), 300, "Visible", "A", "B");
    write_tagged_wav(&music.join(".stash/hidden.wav"), 310, "Hidden", "A", "B");
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Visible"]);

    // The scan skips hidden directories, so a file imported from one must not be tied
    // to the folder — the scan could never confirm it.
    let ids = library.import_files(&[music.join(".stash/hidden.wav")]);
    assert_eq!(ids.len(), 1);
    assert_eq!(library.track(ids[0]).unwrap().root_id, None);
    let playlist = library.create_playlist("p").unwrap();
    library.add_to_playlist(playlist, &ids).unwrap();
    rescan(&library);
    rescan(&library);
    let hidden = library.track(ids[0]).unwrap();
    assert!(hidden.available, "the entry must not grey out after a scan");
    assert_eq!(hidden.root_id, None);
    assert_eq!(library.snapshot().len(), 2);

    // It is still looked after: when the file goes, the playlist entry is kept as
    // unavailable.
    fs::remove_file(music.join(".stash/hidden.wav")).unwrap();
    rescan(&library);
    assert!(!library.track(ids[0]).unwrap().available);
}

#[test]
fn file_moved_between_music_folders_keeps_its_row() {
    let env = TestEnv::new();
    let first = env.music();
    let second = env.dir.path().join("second");
    write_tagged_wav(&first.join("a/song.wav"), 300, "Song", "Artist", "Album");
    write_tagged_wav(&first.join("a/stay.wav"), 310, "Stay", "Artist", "Album");
    write_tagged_wav(&second.join("keep.wav"), 320, "Keep", "Artist", "Album");
    write_tagged_wav(&second.join("plain.wav"), 330, "Plain", "Artist", "Album");
    let library = env.open();
    let root1 = library.add_folder(&first).unwrap();
    let root2 = library.add_folder(&second).unwrap();
    wait_scan(&library);
    assert_eq!(library.snapshot().len(), 4);

    let song = by_title(&library, "Song");
    let plain = by_title(&library, "Plain");
    library.set_favorite(&[song.id], true).unwrap();
    library.record_play(song.id);
    library.record_play(plain.id);
    let playlist = library.create_playlist("mix").unwrap();
    library.add_to_playlist(playlist, &[song.id]).unwrap();

    // First folder -> second folder. The first folder is scanned first: the track is
    // found missing there (and kept, being a favourite) before the file turns up.
    fs::create_dir_all(second.join("moved")).unwrap();
    move_to(first.join("a/song.wav"), second.join("moved/song.wav"));
    rescan(&library);
    let moved = library.track(song.id).expect("the row follows the file");
    assert_eq!(moved.path, second.join("moved/song.wav"));
    assert_eq!(moved.root_id, Some(root2));
    assert!(moved.available && moved.favorite);
    assert_eq!(moved.play_count, 1);
    assert_eq!(
        library.snapshot().len(),
        4,
        "no second row for the moved file"
    );
    assert_eq!(library.playlist_items(playlist)[0].track_id, song.id);

    // Second folder -> first folder. Now the file turns up (first folder) before it is
    // found missing (second folder).
    fs::create_dir_all(first.join("b")).unwrap();
    move_to(second.join("moved/song.wav"), first.join("b/song.wav"));
    rescan(&library);
    let back = library
        .track(song.id)
        .expect("the row follows the file back");
    assert_eq!(back.path, first.join("b/song.wav"));
    assert_eq!(back.root_id, Some(root1));
    assert!(back.available && back.favorite);
    assert_eq!(library.snapshot().len(), 4);
    assert_eq!(library.playlist_items(playlist)[0].track_id, song.id);
    assert_eq!(library.playlist_items(playlist).len(), 1);

    // In that order even a track nothing refers to keeps its row and play count.
    move_to(second.join("plain.wav"), first.join("b/plain.wav"));
    rescan(&library);
    let plain_moved = library
        .track(plain.id)
        .expect("unreferenced row follows too");
    assert_eq!(plain_moved.path, first.join("b/plain.wav"));
    assert_eq!(plain_moved.play_count, 1);
    assert_eq!(library.snapshot().len(), 4);
}

#[test]
fn file_missing_in_one_scan_and_found_in_a_later_one_is_relinked() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/song.wav"), 300, "Song", "Artist", "Album");
    write_tagged_wav(&music.join("a/stay.wav"), 310, "Stay", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let song = by_title(&library, "Song");
    let playlist = library.create_playlist("mix").unwrap();
    library
        .add_to_playlist(playlist, &[song.id, song.id])
        .unwrap();
    assert!(library.save_session(Some(&[(1, song.id)][..]), &[("test_session", "{}")]));

    // The file leaves the library's sight for a while …
    let limbo = env.dir.path().join("limbo");
    fs::create_dir_all(&limbo).unwrap();
    move_to(music.join("a/song.wav"), limbo.join("song.wav"));
    rescan(&library);
    assert!(!library.track(song.id).unwrap().available);
    assert_eq!(library.snapshot().len(), 2);

    // … and comes back somewhere else, under another name, in a later scan (and after
    // a restart, so nothing but the database remembers the missing track).
    drop(library);
    let library = env.open();
    fs::create_dir_all(music.join("c")).unwrap();
    move_to(limbo.join("song.wav"), music.join("c/song renamed.wav"));
    rescan(&library);
    let found = library
        .track(song.id)
        .expect("the unavailable row is reused");
    assert_eq!(found.path, music.join("c/song renamed.wav"));
    assert!(found.available);
    assert_eq!(library.snapshot().len(), 2);
    let items: Vec<i64> = library
        .playlist_items(playlist)
        .iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(items, [song.id, song.id]);
    assert_eq!(library.load_queue(), [(1, song.id)]);
}

#[test]
fn folder_cover_changes_reach_unchanged_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("album/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("album/two.wav"), 310, "Two", "Artist", "Album");
    write_tagged_wav(
        &music.join("other/else.wav"),
        320,
        "Else",
        "Artist",
        "Other",
    );
    let (library, _) = env.open_scanned();
    let one = by_title(&library, "One");
    assert_eq!(one.art_id, None);
    let art_of = |title: &str| by_title(&library, title).art_id.clone();

    // A cover image appears after the first scan.
    let cover = music.join("album/cover.png");
    write_png(&cover, 300, 300);
    rescan(&library);
    let first = art_of("One").expect("the new cover is picked up");
    assert_eq!(art_of("Two").as_deref(), Some(first.as_str()));
    assert_eq!(art_of("Else"), None);
    assert_eq!(
        library.debug_tag_reads(),
        3,
        "no audio file is read again for this"
    );
    assert_eq!(by_title(&library, "One").id, one.id);
    let image = library.load_art_rgba(&first, 600).unwrap();
    assert_eq!((image.width, image.height), (300, 300));
    let snapshot = library.snapshot();
    let album = &snapshot.albums()[snapshot.album_index(one.album_key).unwrap() as usize];
    assert_eq!(album.art_id.as_deref(), Some(first.as_str()));
    drop(snapshot);

    // Nothing changes while the cover stays the same.
    let generation = library.generation();
    rescan(&library);
    assert_eq!(library.generation(), generation);

    // The cover is replaced.
    write_png(&cover, 240, 160);
    rescan(&library);
    let second = art_of("One").expect("the replaced cover is picked up");
    assert_ne!(second, first);
    assert_eq!(art_of("Two").as_deref(), Some(second.as_str()));
    let image = library.load_art_rgba(&second, 600).unwrap();
    assert_eq!((image.width, image.height), (240, 160));

    // A replacement that is not an image means no artwork, not stale artwork.
    fs::write(&cover, noise(3_000, 4)).unwrap();
    rescan(&library);
    assert_eq!(art_of("One"), None);

    // A good cover again, then it is removed.
    write_png(&cover, 200, 200);
    rescan(&library);
    let third = art_of("One").expect("cover is back");
    fs::remove_file(&cover).unwrap();
    rescan(&library);
    assert_eq!(art_of("One"), None);
    assert_eq!(art_of("Two"), None);
    assert_eq!(library.debug_tag_reads(), 3);

    // Rows written before the source of the artwork was recorded (schema v1) are
    // recognised as folder artwork on the next scan and then follow changes too.
    write_png(&cover, 200, 200);
    rescan(&library);
    assert!(art_of("One").is_some());
    drop(library);
    {
        let db = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
        let changed = db
            .execute("UPDATE tracks SET art_from_folder = 0", [])
            .unwrap();
        assert_eq!(changed, 3);
    }
    let library = env.open();
    rescan(&library);
    let before = by_title(&library, "One").art_id.clone().unwrap();
    let _ = third;
    write_png(&cover, 180, 120);
    rescan(&library);
    let after = by_title(&library, "One").art_id.clone().unwrap();
    assert_ne!(after, before);
    assert_eq!(library.debug_tag_reads(), 0);
}

#[test]
fn evicted_covers_are_regenerated_through_one_queue() {
    let env = TestEnv::new();
    let music = env.music();
    const ALBUMS: usize = 12;
    for i in 0..ALBUMS {
        let dir = music.join(format!("album {i}"));
        write_tagged_wav(
            &dir.join("track.wav"),
            300,
            &format!("T{i:02}"),
            "A",
            &format!("Album {i}"),
        );
        write_png(&dir.join("cover.png"), 40 + i as u32 * 4, 40);
    }
    let (library, _) = env.open_scanned();
    let ids: Vec<String> = library
        .snapshot()
        .tracks
        .iter()
        .map(|t| t.art_id.clone().expect("every album has a cover"))
        .collect();
    let distinct: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(distinct.len(), ALBUMS);
    let generation = library.art_generation();
    assert!(ids.iter().all(|id| library.load_art_rgba(id, 64).is_some()));
    assert_eq!(
        library.art_generation(),
        generation,
        "plain loads do not count"
    );

    // The whole cache is evicted; the UI asks for every cover, repeatedly.
    for id in &ids {
        fs::remove_file(library.art_path(id)).unwrap();
    }
    // (The first time a cover is asked for it is not there: nothing makes it again
    // before it is asked for. Asked again, it may be there already where the one
    // that makes them was quicker than this loop, as on the CI's Mac it once was.)
    for id in &ids {
        assert!(library.load_art_rgba(id, 64).is_none());
    }
    for _ in 0..2 {
        for id in &ids {
            let _ = library.load_art_rgba(id, 64);
        }
    }
    // Each cover is regenerated exactly once and announced through the counter.
    wait_until("covers to be regenerated", TIMEOUT, || {
        library.art_generation() >= generation + ALBUMS as u64
    });
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(library.art_generation(), generation + ALBUMS as u64);
    assert!(ids.iter().all(|id| library.load_art_rgba(id, 64).is_some()));

    // An id no track uses cannot be regenerated and does not count.
    assert!(library.load_art_rgba("00000000deadbeef", 64).is_none());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(library.art_generation(), generation + ALBUMS as u64);
    library.shutdown();
}

/// Writes a JPEG of 300 by 200 pixels that says (in an Exif note, as a camera or a
/// scanner writes it) that it lies on its side: a quarter turn clockwise stands it up.
fn write_jpeg_lying_on_its_side(path: &Path) {
    let picture = image::RgbImage::from_fn(300, 200, |x, _| {
        image::Rgb(if x < 150 {
            [220, 20, 20]
        } else {
            [20, 20, 220]
        })
    });
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&picture)
        .unwrap();
    // After the start mark: the note's block, a directory of one entry (orientation:
    // 6), no further directory.
    let mut exif = b"Exif\0\0MM\0\x2a\0\0\0\x08".to_vec();
    exif.extend_from_slice(&[0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0, 0]);
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
    out.extend_from_slice(&(exif.len() as u16 + 2).to_be_bytes());
    out.extend_from_slice(&exif);
    out.extend_from_slice(&jpeg[2..]);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, out).unwrap();
}

/// A version before this one kept a cover as its picture's pixels are stored, whatever
/// the picture said about which way is up, in a file named `<id>.jpg`. Such covers are
/// made again the first time they are shown; one that turns out not to be makeable
/// here (a server's, or of songs whose disk is away) is shown as it is rather than
/// lost.
#[test]
fn covers_made_before_pictures_were_turned_are_made_again_when_shown() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Side/track.wav"), 300, "Side", "A", "Side");
    write_jpeg_lying_on_its_side(&music.join("Side/cover.jpg"));
    write_tagged_wav(&music.join("Plain/track.wav"), 300, "Plain", "A", "Plain");
    write_png(&music.join("Plain/cover.png"), 60, 40);
    let (library, _) = env.open_scanned();
    let cover_of = |title: &str| by_title(&library, title).art_id.clone().expect("a cover");
    let (side, plain) = (cover_of("Side"), cover_of("Plain"));
    let size = |id: &str| {
        library
            .load_art_rgba(id, 600)
            .map(|image| (image.width, image.height))
    };
    // As covers are made now: upright.
    assert_eq!(size(&side), Some((200, 300)));
    assert_eq!(size(&plain), Some((60, 40)));

    // What the version before left of them, and of the cover of a server's track
    // (no song of the library has it).
    let art = env.paths().cache_dir.join("art");
    let before = |id: &str| art.join(&id[..2]).join(format!("{id}.jpg"));
    let server = "00000000deadbeef";
    fs::remove_file(library.art_path(&side)).unwrap();
    image::RgbImage::from_pixel(300, 200, image::Rgb([200, 30, 30]))
        .save(before(&side))
        .unwrap();
    move_to(library.art_path(&plain), before(&plain));
    fs::create_dir_all(before(server).parent().unwrap()).unwrap();
    image::RgbImage::from_pixel(80, 50, image::Rgb([30, 200, 30]))
        .save(before(server))
        .unwrap();
    // Until a cover is made again, the file of the one made before is its file (the
    // system's display of what is playing reads it).
    assert_eq!(library.art_path(&side), before(&side));

    // Shown: made again first, then given.
    let generation = library.art_generation();
    assert_eq!(size(&side), None);
    assert_eq!(size(&plain), None);
    wait_until("the covers to be made again", TIMEOUT, || {
        library.art_generation() >= generation + 2
    });
    assert_eq!(size(&side), Some((200, 300)));
    assert_eq!(size(&plain), Some((60, 40)));
    assert!(!before(&plain).exists());
    // The file of the one that was handed out above (to the system's display, which
    // reads it when it pleases) is not taken away from under it: it stays until the
    // player has told other covers.
    assert!(before(&side).is_file());
    let now = library.art_path(&side);
    assert_ne!(now, before(&side));
    library.art_told(Some(&now));
    assert!(before(&side).is_file());
    library.art_told(None);
    assert!(!before(&side).exists());
    assert!(library.art_path(&side).is_file() && library.art_path(&plain).is_file());

    // The server's cover: nothing can make it again. Once that has been tried it is
    // given as it is, and stays.
    let generation = library.art_generation();
    assert_eq!(size(server), None);
    wait_until("the attempt to make the server's cover", TIMEOUT, || {
        library.art_generation() > generation
    });
    assert_eq!(size(server), Some((80, 50)));
    assert!(before(server).is_file());
    assert_eq!(library.art_path(server), before(server));
    // (Asked for again, it is given at once: nothing is tried and told again.)
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(size(server), Some((80, 50)));
    assert_eq!(library.art_generation(), generation + 1);

    // A cover's file that is no picture goes when it is asked for, and the cover is
    // made again.
    fs::write(library.art_path(&side), b"not a picture").unwrap();
    let generation = library.art_generation();
    assert_eq!(size(&side), None);
    wait_until("the cover to be made again", TIMEOUT, || {
        library.art_generation() > generation
    });
    assert_eq!(size(&side), Some((200, 300)));

    // The same while the disk of a cover's songs is away …
    move_to(library.art_path(&plain), before(&plain));
    let away = env.dir.path().join("music-unplugged");
    move_to(&music, &away);
    rescan(&library);
    assert!(!by_title(&library, "Plain").available);
    let generation = library.art_generation();
    assert_eq!(size(&plain), None);
    wait_until("the attempt to make the cover", TIMEOUT, || {
        library.art_generation() > generation
    });
    assert_eq!(size(&plain), Some((60, 40)));
    assert!(before(&plain).is_file());
    // … and once it is back, the cover is made again like the others.
    move_to(&away, &music);
    rescan(&library);
    let generation = library.art_generation();
    assert_eq!(size(&plain), None);
    wait_until("the cover to be made again", TIMEOUT, || {
        library.art_generation() > generation
    });
    assert_eq!(size(&plain), Some((60, 40)));
    assert!(!before(&plain).exists());
    assert_eq!(library.art_generation(), generation + 1);
    library.shutdown();
}

#[test]
fn concurrent_favourites_and_plays_end_up_published() {
    let env = TestEnv::new();
    let music = env.music();
    for i in 0..4 {
        write_tagged_wav(
            &music.join(format!("t{i}.wav")),
            300 + i * 10,
            &format!("T{i}"),
            "A",
            "B",
        );
    }
    let (library, _) = env.open_scanned();
    let ids: Vec<i64> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    std::thread::scope(|scope| {
        for worker in 0..4usize {
            let library = &library;
            let ids = &ids;
            scope.spawn(move || {
                for round in 0..150usize {
                    let id = ids[(worker + round) % ids.len()];
                    if worker % 2 == 0 {
                        library
                            .set_favorite(&[id], (worker + round) % 3 == 0)
                            .unwrap();
                    } else {
                        library.record_play(id);
                    }
                }
            });
        }
    });
    // Whatever the interleaving was, the published snapshot shows the final state.
    let snapshot = library.snapshot();
    let mut plays = 0;
    for id in &ids {
        let published = snapshot.get(*id).unwrap();
        let current = library.track(*id).unwrap();
        assert_eq!(published.favorite, current.favorite, "track {id}");
        assert_eq!(published.play_count, current.play_count, "track {id}");
        assert_eq!(
            published.last_played_at, current.last_played_at,
            "track {id}"
        );
        plays += current.play_count;
    }
    assert_eq!(plays, 300);
}

/// A link that leads up and out (to the folder above the music folder, to the home
/// folder, to the top of the disk) is not followed: the scan must not wander off over
/// everything the user has because an album folder contained such a link.
#[test]
fn links_that_lead_above_the_music_folder_are_not_followed() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/inside.wav"), 300, "Inside", "A", "B");
    // Next to the music folder, where only a link upwards could reach it.
    write_tagged_wav(
        &env.dir.path().join("elsewhere/private.wav"),
        300,
        "Private",
        "A",
        "B",
    );
    link_to_folder(env.dir.path(), music.join("a/up"));
    let top = env.dir.path().ancestors().last().unwrap();
    link_to_folder(top, music.join("a/everything"));
    // A link to a folder beside it is the ordinary case and still followed.
    let beside = env.dir.path().join("more-music");
    write_tagged_wav(&beside.join("linked.wav"), 300, "Linked", "A", "B");
    link_to_folder(&beside, music.join("more"));

    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Inside", "Linked"]);
}

/// An MP3 as Korean Windows software of the 2000s tagged it: ID3v2.3 text frames that
/// say "Latin-1" and hold the system code page (CP949). The library shows what was meant.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn korean_tags_in_the_old_code_page_are_read_as_korean() {
    let env = TestEnv::new();
    let music = env.music();
    fs::create_dir_all(&music).unwrap();
    let frame = |id: &[u8; 4], text: &[u8]| {
        let mut frame = id.to_vec();
        frame.extend((text.len() as u32 + 1).to_be_bytes());
        frame.extend([0, 0]); // flags
        frame.push(0); // "ISO-8859-1"
        frame.extend(text);
        frame
    };
    // 밤편지 / 아이유 / 꽃갈피 둘 in CP949.
    let mut frames = frame(b"TIT2", b"\xb9\xe3\xc6\xed\xc1\xf6");
    frames.extend(frame(b"TPE1", b"\xbe\xc6\xc0\xcc\xc0\xaf"));
    frames.extend(frame(b"TALB", b"\xb2\xc9\xb0\xa5\xc7\xc7 \xb5\xd1"));
    // A Western title on the same disc stays what it is.
    let mut western = frame(b"TIT2", b"D\xe9j\xe0 Vu");
    western.extend(frame(b"TPE1", b"Beyonc\xe9"));
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gap_a.mp3");
    let audio = fs::read(fixture).unwrap();
    let own_tag = if audio.starts_with(b"ID3") {
        10 + audio[6..10]
            .iter()
            .fold(0usize, |n, b| (n << 7) | usize::from(*b))
    } else {
        0
    };
    for (name, frames) in [("old.mp3", &frames), ("western.mp3", &western)] {
        let size = frames.len() as u32;
        let syncsafe = [
            (size >> 21) as u8 & 0x7F,
            (size >> 14) as u8 & 0x7F,
            (size >> 7) as u8 & 0x7F,
            size as u8 & 0x7F,
        ];
        let mut file = b"ID3\x03\x00\x00".to_vec();
        file.extend(syncsafe);
        file.extend(frames);
        file.extend(&audio[own_tag..]);
        fs::write(music.join(name), file).unwrap();
    }

    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Déjà Vu", "밤편지"]);
    let song = by_title(&library, "밤편지");
    assert_eq!(song.artist, "아이유");
    assert_eq!(song.album, "꽃갈피 둘");
    assert_eq!(by_title(&library, "Déjà Vu").artist, "Beyoncé");
    // Searchable the way Korean titles are, initial consonants included.
    let found = library.snapshot().search("ㅂㅍㅈ");
    assert_eq!(found.len(), 1);
}

/// The ID3v2 tag a DSD file carries, made with the tag library.
fn id3_tag(title: &str, artist: &str, album: &str) -> Vec<u8> {
    use lofty::config::WriteOptions;
    use lofty::id3::v2::Id3v2Tag;
    use lofty::tag::{Accessor, TagExt};
    let mut tag = Id3v2Tag::new();
    tag.set_title(title.into());
    tag.set_artist(artist.into());
    tag.set_album(album.into());
    tag.set_track(3);
    let mut bytes = Vec::new();
    tag.dump_to(&mut bytes, WriteOptions::default()).unwrap();
    bytes
}

/// Formats that play since DSD, Matroska and ADPCM were added: each is in the library
/// as what it is, with its tags, its length and (DSD) its own rate.
#[test]
fn dsd_matroska_and_adpcm_are_added_as_what_they_are() {
    use oneum::audio::dsd::encode::{Modulator, dff, dsf};
    let env = TestEnv::new();
    let music = env.music();
    // Two seconds of DSD64 and one of DSD128, stereo, with tags.
    let bits = |rate: u32, seconds: f64| {
        let samples = (f64::from(rate) * seconds) as u64;
        let mut m = Modulator::new();
        for n in 0..samples {
            m.push(0.4 * (2.0 * std::f64::consts::PI * 440.0 * n as f64 / f64::from(rate)).sin());
        }
        (m.finish(), samples)
    };
    let (b64, n64) = bits(2_822_400, 2.0);
    let tag = id3_tag("밤의 노래", "Pianist", "SACD Album");
    fs::write(
        music.join("one.dsf"),
        dsf(2_822_400, &[b64.clone(), b64.clone()], n64, Some(&tag)),
    )
    .unwrap();
    fs::write(
        music.join("two.dff"),
        dff(
            2_822_400,
            &[b64.clone(), b64],
            Some(&id3_tag("Two", "Pianist", "SACD Album")),
        ),
    )
    .unwrap();
    let (b128, n128) = bits(5_644_800, 1.0);
    fs::write(
        music.join("untagged.dsf"),
        dsf(5_644_800, &[b128.clone(), b128], n128, None),
    )
    .unwrap();
    let mut expected = vec!["Two", "untagged", "밤의 노래"];
    if ffmpeg_or_skip("dsd_matroska_and_adpcm_are_added_as_what_they_are (Matroska, ADPCM)") {
        // ffmpeg puts a Matroska file's title in the segment header, not in its tags,
        // so this one is known by its file name; artist and album are album-level tags.
        ffmpeg_audio(
            &music.join("In Matroska.mka"),
            &["-c:a", "flac"],
            &[
                ("title", "Segment title"),
                ("artist", "Band"),
                ("album", "Live"),
            ],
            None,
        );
        ffmpeg_audio(
            &music.join("ima.wav"),
            &["-c:a", "adpcm_ima_wav"],
            &[],
            None,
        );
        ffmpeg_audio(&music.join("ms.wav"), &["-c:a", "adpcm_ms"], &[], None);
        expected.extend(["In Matroska", "ima", "ms"]);
        if let Some(vorbis) = vorbis_args() {
            ffmpeg_audio(&music.join("In WebM.webm"), &vorbis, &[], None);
            expected.push("In WebM");
        }
    }
    let (library, _) = env.open_scanned();
    let mut want: Vec<String> = expected.iter().map(|t| t.to_string()).collect();
    want.sort();
    assert_eq!(titles(&library), want);
    assert_eq!(library.scan_status().unsupported, 0);

    let one = by_title(&library, "밤의 노래");
    assert_eq!(
        (one.codec.as_str(), one.container.as_str()),
        ("DSD64", "DSF")
    );
    assert_eq!(
        (one.artist.as_str(), one.album.as_str()),
        ("Pianist", "SACD Album")
    );
    assert_eq!(one.track_no, Some(3));
    assert_eq!(one.sample_rate, 2_822_400);
    assert_eq!(one.playback_rate(), 88_200);
    assert_eq!(one.bit_depth, Some(1));
    assert_eq!(one.channels, 2);
    assert!(
        (1_990..=2_000).contains(&one.duration_ms),
        "{}",
        one.duration_ms
    );
    assert!(one.is_lossless());
    let two = by_title(&library, "Two");
    assert_eq!(
        (two.codec.as_str(), two.container.as_str()),
        ("DSD64", "DSDIFF")
    );
    let fast = by_title(&library, "untagged");
    assert_eq!(
        (fast.codec.as_str(), fast.sample_rate),
        ("DSD128", 5_644_800)
    );
    assert_eq!(fast.playback_rate(), 88_200);
    assert!((990..=1_000).contains(&fast.duration_ms));

    if expected.contains(&"ima") {
        let mka = by_title(&library, "In Matroska");
        assert_eq!(
            (mka.codec.as_str(), mka.container.as_str()),
            ("FLAC", "Matroska")
        );
        assert_eq!((mka.artist.as_str(), mka.album.as_str()), ("Band", "Live"));
        assert_eq!(mka.album_artist, "Band");
        assert!(
            (990..=1_010).contains(&mka.duration_ms),
            "{}",
            mka.duration_ms
        );
        for name in ["ima", "ms"] {
            let wav = by_title(&library, name);
            assert_eq!(
                (wav.codec.as_str(), wav.container.as_str()),
                ("ADPCM", "WAV")
            );
            assert!(!wav.is_lossless());
        }
    }
    if expected.contains(&"In WebM") {
        let webm = by_title(&library, "In WebM");
        assert_eq!(
            (webm.codec.as_str(), webm.container.as_str()),
            ("Vorbis", "WebM")
        );
    }
}

#[test]
fn cue_sheet_tracks_take_the_place_of_their_audio_file() {
    let env = TestEnv::new();
    let music = env.music();
    let image = music.join("Live/image.wav");
    write_tagged_wav(&image, 6000, "Whole Concert", "Image Artist", "Image Album");
    write_tagged_wav(&music.join("other.wav"), 300, "Other", "Someone", "Else");
    let library = env.open();
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    assert_eq!(titles(&library), ["Other", "Whole Concert"]);
    let reads = library.debug_tag_reads();

    // A sheet appears next to the file: its tracks replace the file.
    let sheet_path = music.join("Live/image.cue");
    let sheet = |first: &str| {
        format!(
            "PERFORMER \"시트 아티스트\"\nTITLE \"시트 앨범\"\nREM GENRE Jazz\nREM DATE 1999\n\
             REM REPLAYGAIN_ALBUM_GAIN -7.50 dB\nFILE \"image.wav\" WAVE\n\
             \x20 TRACK 01 AUDIO\n    TITLE \"{first}\"\n    INDEX 01 00:00:00\n\
             \x20 TRACK 02 AUDIO\n    TITLE \"둘째 곡\"\n    PERFORMER \"Guest\"\n\
             \x20   REM REPLAYGAIN_TRACK_GAIN -3.00 dB\n    INDEX 00 00:01:50\n    INDEX 01 00:02:00\n\
             \x20 TRACK 03 AUDIO\n    INDEX 01 00:04:30\n"
        )
    };
    fs::write(&sheet_path, sheet("첫 곡")).unwrap();
    rescan(&library);
    // A track without a title of its own is named by its number.
    assert_eq!(titles(&library), ["Other", "Track 03", "둘째 곡", "첫 곡"]);
    assert_eq!(
        library.debug_tag_reads(),
        reads + 1,
        "the file is read once"
    );
    let snapshot = library.snapshot();
    assert!(
        snapshot.tracks.iter().all(|t| t.path != image),
        "the file is not also there alone"
    );
    let second = by_title(&library, "둘째 곡");
    assert_eq!(second.path, sheet_path.join("02"));
    assert_eq!(
        oneum::library::cue::backing_file(&second.path),
        sheet_path.as_path()
    );
    assert_eq!(
        oneum::library::cue::real_file(&second.path).as_ref(),
        image.as_path()
    );
    assert_eq!(
        (second.artist.as_str(), second.album_artist.as_str()),
        ("Guest", "시트 아티스트")
    );
    assert_eq!(second.album, "시트 앨범");
    assert_eq!((second.track_no, second.year), (Some(2), Some(1999)));
    assert_eq!(second.genre, "Jazz");
    // INDEX 01 is where a track starts: 2.0 s to 4.4 s.
    assert_eq!(second.duration_ms, 2400);
    assert_eq!(second.replaygain.track_gain_db, Some(-3.0));
    assert_eq!(second.replaygain.album_gain_db, Some(-7.5));
    assert_eq!((second.codec.as_str(), second.sample_rate), ("PCM", 8000));
    let third = by_title(&library, "Track 03");
    assert_eq!(third.duration_ms, 1600, "the last track runs to the end");
    assert_eq!(third.artist, "시트 아티스트");
    assert_eq!(third.album_key, second.album_key, "one album");

    // Nothing changed: nothing is read again.
    let generation = library.generation();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads + 1);
    assert_eq!(library.generation(), generation);
    let status = library.scan_status();
    assert_eq!((status.files_found, status.files_done), (4, 4));

    // The sheet is edited: its tracks are read again and keep their identity.
    // (With a time of its own: it is as long as before, and the clock of a Windows disk
    // may not have moved on since.)
    fs::write(&sheet_path, sheet("Opening")).unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(1);
    set_modified(&sheet_path, later);
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads + 2);
    let opening = by_title(&library, "Opening");
    assert_eq!(opening.path, sheet_path.join("01"));
    assert_eq!(by_title(&library, "둘째 곡").id, second.id);
    assert_eq!(library.snapshot().len(), 4);

    // A second sheet for the same file adds nothing.
    fs::write(music.join("Live/zz.cue"), sheet("Again")).unwrap();
    rescan(&library);
    assert_eq!(library.snapshot().len(), 4);
    assert!(
        library.snapshot().tracks.iter().all(|t| t.title != "Again"),
        "the first sheet by name has the file"
    );
    fs::remove_file(music.join("Live/zz.cue")).unwrap();

    // A track taken out of the sheet goes; the one before it now runs to the end.
    let two_tracks = sheet("Opening");
    let two_tracks = &two_tracks[..two_tracks.find("  TRACK 03").unwrap()];
    fs::write(&sheet_path, two_tracks).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Opening", "Other", "둘째 곡"]);
    assert_eq!(by_title(&library, "둘째 곡").duration_ms, 4000);

    // The sheet goes: the file is there alone again.
    fs::remove_file(&sheet_path).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Other", "Whole Concert"]);
}

/// Trouble with a sheet or its file never costs tracks that are there: a sheet that
/// cannot be read keeps its tracks, and a file whose sheet's tracks could not be read
/// stays in the library as it was.
#[test]
fn cue_sheet_trouble_keeps_the_tracks_that_are_there() {
    let env = TestEnv::new();
    let music = env.music();
    let image = music.join("Live/image.wav");
    write_tagged_wav(&image, 3000, "Whole Concert", "Image Artist", "Image Album");
    let library = env.open();
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    let whole = by_title(&library, "Whole Concert");
    let sheet_path = music.join("Live/image.cue");
    let sheet = "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
                 \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n";

    // The file cannot be read when its sheet appears: no tracks come of the sheet, and
    // the file stays (it is not taken as replaced).
    let locked = Unreadable::new(&image);
    fs::write(&sheet_path, sheet).unwrap();
    rescan(&library);
    drop(locked);
    assert_eq!(titles(&library), ["Whole Concert"]);
    assert_eq!(by_title(&library, "Whole Concert").id, whole.id);
    // Readable again: now the sheet's tracks take its place.
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    let one = by_title(&library, "One");

    // The sheet cannot be read for a while: its tracks are kept as they are, and its
    // file is not taken in alone meanwhile (known by the size the tracks recorded).
    let locked = Unreadable::new(&sheet_path);
    let unreadable = fs::read(&sheet_path).is_err();
    rescan(&library);
    drop(locked);
    if unreadable {
        assert_eq!(titles(&library), ["One", "Two"], "not the file alone");
        assert_eq!(by_title(&library, "One").id, one.id);
    }
    // Readable again: the same rows.
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    assert_eq!(by_title(&library, "One").id, one.id);

    // A sheet made unusable (not a sheet any more) is the sheet gone.
    fs::write(&sheet_path, "not a sheet").unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Whole Concert"]);

    // The only album of the music folder: deleting its sheet also brings the file back
    // alone (the file, found by its size, shows that the folder is the one it was).
    fs::write(&sheet_path, sheet).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    fs::remove_file(&sheet_path).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Whole Concert"]);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
}

/// A sheet written on another system may spell its file's name in other letter case
/// (or another Unicode form) than the folder does. Its tracks are taken in, and the file
/// is not taken in alone beside them.
#[test]
fn a_sheet_that_spells_its_file_otherwise_still_covers_it() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(
        &music.join("Live/Image.wav"),
        3000,
        "Whole Concert",
        "Band",
        "Live",
    );
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"IMAGE.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["One", "Two"]);
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
}

/// A sheet may say tracks start beyond the end of its file (a sheet for a longer rip):
/// those are no tracks, and the one before them ends with the file (its length, what
/// plays of it, and the file check agree). The sheet is not read again for that at
/// every scan, nor for a track the user removed from the library, which stays out as
/// a file's does.
#[test]
fn a_sheet_track_past_the_end_is_not_read_again_and_again() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n\
         \x20 TRACK 03 AUDIO\n    TITLE \"Beyond\"\n    INDEX 01 00:10:00\n\
         \x20 TRACK 04 AUDIO\n    TITLE \"Further\"\n    INDEX 01 00:20:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["One", "Two"]);
    assert_eq!(
        by_title(&library, "Two").duration_ms,
        2000,
        "to the end of the file"
    );
    assert!(library.check_files());
    assert!(library.wait_for_checks(Duration::from_secs(60)));
    for title in ["One", "Two"] {
        let check = by_title(&library, title).check.expect("checked");
        assert_ne!(
            check.verdict,
            oneum::model::CheckVerdict::Damaged,
            "{title}"
        );
    }
    let reads = library.debug_tag_reads();
    rescan(&library);
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "not read again");

    library
        .remove_tracks(&[by_title(&library, "Two").id])
        .unwrap();
    rescan(&library);
    rescan(&library);
    assert_eq!(titles(&library), ["One"], "what was removed stays out");
    assert_eq!(
        library.debug_tag_reads(),
        reads,
        "and the sheet is not read for it"
    );
}

/// A removed song's file that is renamed is a new one, also where only the case of its
/// letters is another: it is in the library, and removed no longer. (On a disk that does
/// not tell the cases apart the old name still answers, and stayed on the list of
/// removed files: another song put there under that name later was passed over, and
/// played as the one that had been there.)
#[test]
fn a_removed_songs_file_renamed_in_its_letters_case_is_removed_no_longer() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("song.wav"), 300, "First", "Artist", "Album");
    write_tagged_wav(&music.join("other.wav"), 340, "Other", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library
        .remove_tracks(&[by_title(&library, "First").id])
        .unwrap();
    assert_eq!(library.removed_count(), 1);

    move_to(music.join("song.wav"), music.join("Song.wav"));
    rescan(&library);
    assert_eq!(titles(&library), ["First", "Other"]);
    assert_eq!(library.removed_count(), 0);

    fs::remove_file(music.join("Song.wav")).unwrap();
    write_tagged_wav(&music.join("song.wav"), 500, "Second", "Artist", "Album");
    rescan(&library);
    assert_eq!(titles(&library), ["Other", "Second"]);
}

/// A song removed from the library is not taken in again by the next scan of its
/// folder (which runs at every start): the file is still there, but it is remembered
/// as removed, also by the next run. (It used to be back as a new song.) Opening the
/// file by hand takes it in again.
#[test]
fn a_removed_song_stays_out_until_its_file_is_opened_again() {
    let env = TestEnv::new();
    let music = env.music();
    // Two files with the same tags: removing one must not depend on the other.
    write_tagged_wav(&music.join("a/song.wav"), 300, "Same", "Artist", "Album");
    write_tagged_wav(&music.join("b/song.wav"), 320, "Same", "Artist", "Album");
    write_tagged_wav(&music.join("a/other.wav"), 340, "Other", "Artist", "Album");
    let removed_file = music.join("a/song.wav");
    {
        let (library, _) = env.open_scanned();
        assert_eq!(titles(&library), ["Other", "Same", "Same"]);
        let reads = library.debug_tag_reads();
        let id = library
            .snapshot()
            .tracks
            .iter()
            .find(|t| t.path == removed_file)
            .unwrap()
            .id;
        library.remove_tracks(&[id]).unwrap();
        assert!(removed_file.is_file(), "the file is not touched");
        assert_eq!(titles(&library), ["Other", "Same"]);

        rescan(&library);
        rescan(&library);
        assert_eq!(titles(&library), ["Other", "Same"], "a scan leaves it out");
        assert_eq!(library.debug_tag_reads(), reads, "without reading it again");
        library.shutdown();
    }

    // The next run scans the folder as every start does: still out.
    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["Other", "Same"]);
    assert!(
        library
            .snapshot()
            .tracks
            .iter()
            .all(|t| t.path != removed_file),
        "the one that was removed, not its namesake"
    );

    // Opened by hand, it is in again, and stays in.
    assert_eq!(
        library
            .import_files(std::slice::from_ref(&removed_file))
            .len(),
        1
    );
    assert_eq!(titles(&library), ["Other", "Same", "Same"]);
    rescan(&library);
    assert_eq!(titles(&library), ["Other", "Same", "Same"]);
    library.shutdown();
    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["Other", "Same", "Same"]);
}

/// An album whose songs name no album artist is told apart by its folder. When the
/// app's container gets another path (an iPhone app that is updated), the album stays
/// one album: also with a song that is put into its folder afterwards. What was kept
/// under the album's key (a pin) is told which key it has now.
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn an_album_told_by_its_folder_stays_one_when_the_container_moves() {
    use oneum::library::LibraryPaths;
    let dir = tempfile::tempdir().unwrap();
    let paths = |home: &Path| LibraryPaths {
        data_dir: home.join("Library/data"),
        cache_dir: home.join("Library/cache"),
    };
    let before = dir.path().join("Application/A");
    let music = before.join("Documents");
    write_tagged_wav(&music.join("Album/one.wav"), 1000, "One", "Band", "Album");
    write_tagged_wav(&music.join("Album/two.wav"), 1100, "Two", "Band", "Album");
    let key_before = {
        let (library, _) = Library::open_in_home(paths(&before), &before).unwrap();
        library.add_folder(&music).unwrap();
        wait_scan(&library);
        assert_eq!(library.snapshot().albums().len(), 1);
        let key = by_title(&library, "One").album_key;
        library.shutdown();
        key
    };

    let after = dir.path().join("Application/B");
    move_to(&before, &after);
    let (library, report) = Library::open_in_home(paths(&after), &after).unwrap();
    let key_after = by_title(&library, "One").album_key;
    assert_ne!(key_after, key_before, "the folder's path is in the key");
    assert_eq!(report.album_keys_changed, [(key_before, key_after)]);
    assert_eq!(by_title(&library, "Two").album_key, key_after);
    // A pin of the album follows.
    let mut settings = oneum::app::settings::Settings {
        pinned: vec![oneum::app::settings::Pin::Album(key_before)],
        ..Default::default()
    };
    assert!(settings.follow_album_keys(&report.album_keys_changed));
    assert_eq!(
        settings.pinned,
        [oneum::app::settings::Pin::Album(key_after)]
    );

    // A song that comes into the folder now belongs to the same album.
    write_tagged_wav(
        &after.join("Documents/Album/three.wav"),
        1200,
        "Three",
        "Band",
        "Album",
    );
    rescan(&library);
    let snapshot = library.snapshot();
    assert_eq!(snapshot.len(), 3);
    assert_eq!(snapshot.albums().len(), 1, "one album still");
    assert_eq!(by_title(&library, "Three").album_key, key_after);
    library.shutdown();

    // Opened again where it is: nothing changes any more.
    let (library, report) = Library::open_in_home(paths(&after), &after).unwrap();
    assert!(report.album_keys_changed.is_empty());
    assert_eq!(library.snapshot().albums().len(), 1);
}

/// An iPhone app's container moves when the app is updated: what was removed from the
/// library is still removed in the new place (it is known by its path, which moves
/// with the tracks'), and can still be brought back.
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn removed_songs_stay_out_when_the_apps_container_moves() {
    use oneum::library::LibraryPaths;
    let dir = tempfile::tempdir().unwrap();
    let paths = |home: &Path| LibraryPaths {
        data_dir: home.join("Library/data"),
        cache_dir: home.join("Library/cache"),
    };
    let before = dir.path().join("Application/A");
    let music = before.join("Documents");
    write_tagged_wav(&music.join("Album/one.wav"), 1000, "One", "Band", "Album");
    write_tagged_wav(&music.join("Album/two.wav"), 1100, "Two", "Band", "Album");
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    {
        let (library, _) = Library::open_in_home(paths(&before), &before).unwrap();
        library.add_folder(&music).unwrap();
        wait_scan(&library);
        assert_eq!(titles(&library), ["First", "One", "Second", "Two"]);
        library
            .remove_tracks(&[
                by_title(&library, "Two").id,
                by_title(&library, "Second").id,
            ])
            .unwrap();
        rescan(&library);
        assert_eq!(titles(&library), ["First", "One"]);
        library.shutdown();
    }

    let after = dir.path().join("Application/B");
    move_to(&before, &after);
    let (library, _) = Library::open_in_home(paths(&after), &after).unwrap();
    assert_eq!(library.removed_count(), 2);
    rescan(&library);
    rescan(&library);
    assert_eq!(
        titles(&library),
        ["First", "One"],
        "still out in the new place"
    );
    assert_eq!(library.removed_count(), 2, "and still known as removed");

    library.restore_removed();
    wait_scan(&library);
    assert_eq!(titles(&library), ["First", "One", "Second", "Two"]);
    assert_eq!(library.removed_count(), 0);
}

/// "Bring Back Removed Songs": everything that was removed is in the library again
/// with one scan, and nothing is remembered as removed any more.
#[test]
fn removed_songs_can_all_be_brought_back() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("two.wav"), 320, "Two", "Artist", "Album");
    write_tagged_wav(&music.join("three.wav"), 340, "Three", "Artist", "Album");
    let (library, _) = env.open_scanned();
    assert_eq!(library.removed_count(), 0);
    library
        .remove_tracks(&[by_title(&library, "One").id, by_title(&library, "Two").id])
        .unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Three"]);
    assert_eq!(library.removed_count(), 2);
    library.shutdown();

    let library = env.open();
    assert_eq!(library.removed_count(), 2, "the next run still knows");
    library.restore_removed();
    wait_scan(&library);
    assert_eq!(titles(&library), ["One", "Three", "Two"]);
    assert_eq!(library.removed_count(), 0);
}

/// A song that was brought back while the list of removed ones could not be written is
/// in the library, and nothing else: not counted as removed after the next start, and
/// what changes in its file is seen.
#[test]
fn a_song_brought_back_on_a_full_disk_is_not_removed_at_the_next_start() {
    let env = TestEnv::new();
    let file = env.music().join("one.wav");
    write_tagged_wav(&file, 300, "One", "Artist", "Album");
    write_tagged_wav(&env.music().join("two.wav"), 320, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library
        .remove_tracks(&[by_title(&library, "One").id])
        .unwrap();
    let other = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE DELETE ON removed_files \
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END",
        )
        .unwrap();
    library.restore_removed();
    wait_scan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    library.shutdown();
    other.execute_batch("DROP TRIGGER refuse").unwrap();

    let library = env.open();
    assert_eq!(library.removed_count(), 0);
    write_tagged_wav(&file, 300, "One, renamed", "Artist", "Album");
    rescan(&library);
    assert_eq!(titles(&library), ["One, renamed", "Two"]);
    library.shutdown();
    // Put right for good, not at every start.
    let listed: i64 = other
        .query_row("SELECT COUNT(*) FROM removed_files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(listed, 0);
}

/// What was removed is forgotten with its folder (added again, the folder is taken in
/// whole), and when the file itself is gone: a file that turns up under that name
/// later is a new one.
#[test]
fn removed_songs_are_forgotten_with_their_folder_or_their_file() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("two.wav"), 320, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library
        .remove_tracks(&[by_title(&library, "Two").id])
        .unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["One"]);

    // The file goes, a full scan sees that, and another file comes under its name.
    fs::remove_file(music.join("two.wav")).unwrap();
    rescan(&library);
    write_tagged_wav(&music.join("two.wav"), 500, "Two Again", "Artist", "Album");
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two Again"]);

    // Removed, and then the folder is removed and added again: all of it is there.
    library
        .remove_tracks(&[by_title(&library, "One").id])
        .unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["Two Again"]);
    let root = library.roots()[0].id;
    library.remove_folder(root).unwrap();
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    assert_eq!(titles(&library), ["One", "Two Again"]);
}

/// A song whose file has gone is kept in the list where something was done with it.
/// Removed from there, it leaves its name to the next file: one that is put under it is
/// in the library as any other. (The name was remembered as that of a file to be left
/// out, until a whole scan or the next start came by before the new file did: a song
/// ripped anew under its old name did not show up at all.) While the folder is away the
/// file may be there still, and stays removed.
#[test]
fn a_missing_song_that_is_removed_leaves_its_name_to_the_next_file() {
    let env = TestEnv::new();
    let music = env.music();
    let folder = music.join("album");
    fs::create_dir_all(&folder).unwrap();
    write_tagged_wav(&folder.join("one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&folder.join("two.wav"), 320, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let two = by_title(&library, "Two").id;
    library.set_favorite(&[two], true).unwrap();
    // (What the file watcher asks for: a scan of the one folder.)
    fs::remove_file(folder.join("two.wav")).unwrap();
    library.debug_rescan_dirs(std::slice::from_ref(&folder));
    wait_scan(&library);
    assert!(!library.track(two).unwrap().available);
    library.remove_tracks(&[two]).unwrap();
    wait_scan(&library);
    write_tagged_wav(&folder.join("two.wav"), 500, "Two Again", "Artist", "Album");
    library.debug_rescan_dirs(std::slice::from_ref(&folder));
    wait_scan(&library);
    assert_eq!(titles(&library), ["One", "Two Again"]);
    assert_eq!(library.removed_count(), 0);

    // The same while the drive with the folder is away.
    let one = by_title(&library, "One").id;
    let away = music.with_file_name("away");
    move_to(&music, &away);
    fs::create_dir(&music).unwrap();
    rescan(&library);
    assert!(!library.track(one).unwrap().available);
    library.remove_tracks(&[one]).unwrap();
    wait_scan(&library);
    assert_eq!(library.removed_count(), 1);
    fs::remove_dir(&music).unwrap();
    move_to(&away, &music);
    rescan(&library);
    assert_eq!(titles(&library), ["Two Again"]);
}

/// A song of a music folder is moved over a file outside of it that the library knows
/// from having been opened: one scan finds it there, with what was done with it. (The
/// file it was moved to is read after the folder, and was still the old song when the
/// song that went was looked for: it stood as missing until the next scan.)
#[test]
fn a_song_moved_over_an_opened_file_is_found_by_one_scan() {
    let env = TestEnv::new();
    let music = env.music();
    let downloads = resolved(env.dir.path()).join("downloads");
    fs::create_dir_all(&downloads).unwrap();
    write_tagged_wav(&music.join("one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("two.wav"), 320, "Two", "Artist", "Album");
    write_tagged_wav(&downloads.join("x.wav"), 700, "Old", "Other", "Else");
    let (library, _) = env.open_scanned();
    library.import_files(&[downloads.join("x.wav")]);
    library
        .set_favorite(&[by_title(&library, "One").id], true)
        .unwrap();

    move_to(music.join("one.wav"), downloads.join("x.wav"));
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    let one = by_title(&library, "One");
    assert!(one.available);
    assert!(one.favorite);
    assert_eq!(one.path, downloads.join("x.wav"));
}

/// The same between two music folders, whichever is scanned first; and a song that is
/// missing because its folder is away stays the song it is, though a file that is like
/// it takes the place of another.
#[test]
fn a_song_moved_over_a_file_of_another_folder_is_found_by_one_scan() {
    for turned in [false, true] {
        let env = TestEnv::new();
        let first = env.music();
        let second = resolved(env.dir.path()).join("second");
        fs::create_dir_all(&second).unwrap();
        let (from, to) = if turned {
            (&second, &first)
        } else {
            (&first, &second)
        };
        write_tagged_wav(&from.join("one.wav"), 300, "One", "Artist", "Album");
        write_tagged_wav(&from.join("two.wav"), 320, "Two", "Artist", "Album");
        write_tagged_wav(&to.join("x.wav"), 700, "Old", "Other", "Else");
        write_tagged_wav(&to.join("y.wav"), 720, "Kept", "Other", "Else");
        let (library, _) = env.open_scanned();
        library.add_folder(&second).unwrap();
        wait_scan(&library);
        for title in ["One", "Two"] {
            library
                .set_favorite(&[by_title(&library, title).id], true)
                .unwrap();
        }
        move_to(from.join("one.wav"), to.join("x.wav"));
        rescan(&library);
        assert_eq!(titles(&library), ["Kept", "One", "Two"], "turned: {turned}");
        let one = by_title(&library, "One");
        assert!(one.available && one.favorite, "turned: {turned}");
        assert_eq!(one.path, to.join("x.wav"));

        // (What came in the last minutes is a file that a song may have gone to
        // wherever its folder is.)
        library.debug_forget_recently_added();
        let away = from.with_file_name("away");
        move_to(from, &away);
        fs::copy(away.join("two.wav"), to.join("y.wav")).unwrap();
        rescan(&library);
        move_to(&away, from);
        rescan(&library);
        assert_eq!(titles(&library), ["One", "Two", "Two"], "turned: {turned}");
        let two = library.snapshot();
        let two = two
            .tracks
            .iter()
            .find(|t| t.path == from.join("two.wav"))
            .unwrap();
        assert!(two.available && two.favorite, "turned: {turned}");
    }
}

/// A song removed from the library stays removed while its folder is merely away (a
/// drive that left its mount point): that its file is not there says as little as it
/// does of the folder's other songs, which are kept. (It was forgotten as removed, and
/// was back as a new song with the drive.)
#[test]
fn removed_songs_are_not_forgotten_while_their_folder_is_away() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 320, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library
        .remove_tracks(&[by_title(&library, "Two").id])
        .unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["One"]);
    assert_eq!(library.removed_count(), 1);

    let away = env.dir.path().join("elsewhere");
    move_to(music.join("a"), &away);
    rescan(&library);
    assert_eq!(library.removed_count(), 1, "still known as removed");
    move_to(&away, music.join("a"));
    rescan(&library);
    assert_eq!(
        titles(&library),
        ["One"],
        "and still out with the folder back"
    );
    assert!(by_title(&library, "One").available);
}

/// The same for a folder every song of which was removed from the library: with no
/// song left to tell by, nothing shows that the folder is there, and nothing is
/// forgotten. Once one of the removed files is seen again, those that are gone are
/// forgotten as before.
#[test]
fn removed_songs_of_a_folder_with_no_other_song_are_not_forgotten_while_it_is_away() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("a/two.wav"), 320, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    library
        .remove_tracks(&[by_title(&library, "One").id, by_title(&library, "Two").id])
        .unwrap();
    rescan(&library);
    assert!(titles(&library).is_empty());
    assert_eq!(library.removed_count(), 2);

    let away = env.dir.path().join("elsewhere");
    move_to(music.join("a"), &away);
    rescan(&library);
    assert_eq!(library.removed_count(), 2, "still known as removed");
    move_to(&away, music.join("a"));
    rescan(&library);
    assert!(
        titles(&library).is_empty(),
        "still out with the folder back"
    );

    // One of the two files is deleted, in the folder that is plainly there.
    fs::remove_file(music.join("a/two.wav")).unwrap();
    rescan(&library);
    assert_eq!(library.removed_count(), 1, "the file that is gone");
    write_tagged_wav(
        &music.join("a/two.wav"),
        500,
        "Two Again",
        "Artist",
        "Album",
    );
    rescan(&library);
    assert_eq!(titles(&library), ["Two Again"]);
}

/// The same where another file lies in the place that the drive left, and the songs are
/// removed while they are missing: with none of its songs left the folder was in doubt
/// no longer, and the other file then stood for all of it.
#[test]
fn missing_songs_that_are_removed_stay_out_when_their_drive_returns() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("one.wav"), 300, "One", "Artist", "Album");
    write_tagged_wav(&music.join("two.wav"), 320, "Two", "Artist", "Album");
    let (library, _) = env.open_scanned();
    let songs = [by_title(&library, "One").id, by_title(&library, "Two").id];
    let away = music.with_file_name("away");
    move_to(&music, &away);
    fs::create_dir(&music).unwrap();
    write_tagged_wav(&music.join("stray.wav"), 340, "Stray", "Other", "Else");
    rescan(&library);
    assert!(
        songs
            .iter()
            .all(|&id| !library.track(id).unwrap().available)
    );
    library.remove_tracks(&songs).unwrap();
    wait_scan(&library);
    for _ in 0..2 {
        rescan(&library);
        assert_eq!(library.removed_count(), 2, "still known as removed");
    }
    fs::remove_dir_all(&music).unwrap();
    move_to(&away, &music);
    rescan(&library);
    let available: Vec<String> = (library.snapshot().tracks.iter())
        .filter(|track| track.available)
        .map(|track| track.title.clone())
        .collect();
    assert_eq!(available, [""; 0], "neither is back as a new song");
}

/// A removed song whose file is reached through a link out of the music folder (part
/// of the collection on another drive) stays removed while that drive is away: the
/// link leads nowhere then, which is not the file being gone.
#[test]
fn removed_songs_behind_a_link_are_not_forgotten_while_its_drive_is_away() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("here.wav"), 300, "Here", "Artist", "Album");
    let external = env.dir.path().join("external-drive");
    write_tagged_wav(&external.join("far.wav"), 320, "Far", "Artist", "Album");
    write_tagged_wav(&external.join("near.wav"), 340, "Near", "Artist", "Album");
    link_to_folder(&external, music.join("linked"));
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Far", "Here", "Near"]);
    library
        .remove_tracks(&[by_title(&library, "Far").id])
        .unwrap();
    rescan(&library);
    assert_eq!(library.removed_count(), 1);

    let unplugged = env.dir.path().join("external-unplugged");
    move_to(&external, &unplugged);
    rescan(&library);
    assert_eq!(library.removed_count(), 1, "still known as removed");
    move_to(&unplugged, &external);
    rescan(&library);
    assert_eq!(titles(&library), ["Here", "Near"], "and still out");
}

/// A CUE sheet whose folder was away for a scan is not read again when the folder is
/// back: what was recorded of its reading is kept, as its tracks are. (The record went
/// with the scan that found the folder empty, and every sheet was read again.)
#[test]
fn a_sheet_is_not_read_again_after_its_folder_was_away() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["One", "Two"]);
    let reads = library.debug_tag_reads();

    let away = env.dir.path().join("elsewhere");
    move_to(music.join("Live"), &away);
    rescan(&library);
    assert!(library.snapshot().tracks.iter().all(|t| !t.available));
    move_to(&away, music.join("Live"));
    rescan(&library);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
    assert_eq!(library.debug_tag_reads(), reads, "nothing is read again");
}

/// Every track of a CUE sheet removed: the sheet's file does not come back in their
/// place as one long song.
#[test]
fn removing_every_track_of_a_sheet_does_not_bring_its_file_back_whole() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    write_tagged_wav(
        &music.join("Live/single.wav"),
        300,
        "Single",
        "Band",
        "Live",
    );
    {
        let (library, _) = env.open_scanned();
        assert_eq!(titles(&library), ["One", "Single", "Two"]);
        let ids: Vec<_> = ["One", "Two"]
            .iter()
            .map(|title| by_title(&library, title).id)
            .collect();
        library.remove_tracks(&ids).unwrap();
        rescan(&library);
        assert_eq!(titles(&library), ["Single"]);
        library.shutdown();
    }
    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["Single"], "after a restart too");
}

/// A sheet none of whose tracks lie within its file (another disc's sheet under this
/// disc's name) is no sheet for it: the file is there alone, as without the sheet, and
/// stays so without being read again. Once the file is one the sheet fits, its tracks
/// take its place.
#[test]
fn a_sheet_with_no_track_within_its_file_leaves_the_file_alone() {
    let env = TestEnv::new();
    let music = env.music();
    let image = music.join("Live/image.wav");
    write_tagged_wav(&image, 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:05:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:06:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["Whole"]);
    let whole = by_title(&library, "Whole");
    let reads = library.debug_tag_reads();
    rescan(&library);
    rescan(&library);
    assert_eq!(titles(&library), ["Whole"]);
    assert_eq!(by_title(&library, "Whole").id, whole.id);
    assert_eq!(library.debug_tag_reads(), reads, "not read again");

    // The whole concert after all: the sheet fits now.
    write_tagged_wav(&image, 8000, "Whole", "Band", "Live");
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
}

/// The file of a sheet becomes shorter (a re-rip of less): its tracks that now start
/// beyond its end leave the library, and once none fits, the file is there alone, with
/// none of the old tracks beside it. Nothing is read again at the scans after that.
#[test]
fn sheet_tracks_past_a_shorter_file_leave() {
    let env = TestEnv::new();
    let music = env.music();
    let image = music.join("Live/image.wav");
    write_tagged_wav(&image, 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:01:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    assert_eq!(titles(&library), ["One", "Two"]);
    let one = by_title(&library, "One");

    write_tagged_wav(&image, 1500, "Whole", "Band", "Live");
    rescan(&library);
    assert_eq!(titles(&library), ["One"], "Two starts beyond the end now");
    assert_eq!(by_title(&library, "One").id, one.id);
    assert_eq!(by_title(&library, "One").duration_ms, 500);
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "not read again");

    write_tagged_wav(&image, 800, "Whole", "Band", "Live");
    rescan(&library);
    assert_eq!(
        titles(&library),
        ["Whole"],
        "the file alone, no old track beside it"
    );
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(titles(&library), ["Whole"]);
    assert_eq!(library.debug_tag_reads(), reads, "not read again");
}

/// A track that a shorter re-rip leaves out, but that the library keeps (a favourite),
/// stays as unavailable: it is not brought back as playable, and does not have its
/// sheet read again at every scan. A longer rip brings it back.
#[test]
fn a_kept_track_past_a_shorter_file_is_left_alone() {
    let env = TestEnv::new();
    let music = env.music();
    let image = music.join("Live/image.wav");
    write_tagged_wav(&image, 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:01:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:02:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    let two = by_title(&library, "Two");
    library.set_favorite(&[two.id], true).unwrap();

    write_tagged_wav(&image, 1500, "Whole", "Band", "Live");
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"], "kept, as a favourite");
    assert!(!by_title(&library, "Two").available);
    let reads = library.debug_tag_reads();
    rescan(&library);
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "not read again");
    assert!(!by_title(&library, "Two").available, "not brought back");

    write_tagged_wav(&image, 3000, "Whole", "Band", "Live");
    rescan(&library);
    let back = by_title(&library, "Two");
    assert_eq!(back.id, two.id);
    assert!(back.available && back.favorite);
}

/// A folder none of whose known files were found is in doubt (another drive at its
/// path?): its tracks are kept as unavailable. That doubt is about the tracks from
/// before. A file added since, and deleted later, leaves the library like any other,
/// while other files added since are still there.
#[test]
fn a_file_added_since_a_folder_came_into_doubt_can_go() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("old.wav"), 1000, "Old", "Band", "Then");
    let (library, _) = env.open_scanned();
    fs::remove_file(music.join("old.wav")).unwrap();
    write_tagged_wav(&music.join("new1.wav"), 1000, "New One", "Band", "Now");
    write_tagged_wav(&music.join("new2.wav"), 1200, "New Two", "Band", "Now");
    rescan(&library);
    assert_eq!(titles(&library), ["New One", "New Two", "Old"]);
    assert!(!by_title(&library, "Old").available, "kept, in doubt");

    fs::remove_file(music.join("new1.wav")).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["New Two", "Old"], "New One is gone");
    assert!(!by_title(&library, "Old").available, "still kept");
    assert!(by_title(&library, "New Two").available);
}

/// What the randomized test below knows of one album folder.
#[derive(Clone, Debug)]
struct ModelAlbum {
    /// Length of `image.wav`, if it is there.
    audio_ms: Option<u64>,
    /// `image.cue` and `zz.cue`, in the order the scan meets them.
    sheets: [ModelSheet; 2],
}

#[derive(Clone, Debug, PartialEq)]
enum ModelSheet {
    None,
    /// A `.cue` that is not a sheet.
    Garbage,
    /// A sheet for a file that is not there.
    OtherFile,
    /// The letter its titles begin with, and `(number, start in seconds)`.
    Tracks(char, Vec<(u32, u64)>),
}

impl ModelAlbum {
    /// The titles the album's folder gives, with their lengths. The first sheet that is
    /// for the file has it; with no track of that sheet within the file, or no such
    /// sheet, the file is there alone.
    /// Each with the path the library knows it by (`dir` is the album's folder): the
    /// file itself, or the sheet's path with the track's number.
    fn expected_at(&self, album: usize, dir: &Path) -> Vec<(std::path::PathBuf, String, u64)> {
        let Some(total) = self.audio_ms else {
            return Vec::new();
        };
        let alone = vec![(dir.join("image.wav"), format!("W{album}"), total)];
        let claiming = self
            .sheets
            .iter()
            .zip(["image.cue", "zz.cue"])
            .find_map(|(sheet, name)| match sheet {
                ModelSheet::Tracks(letter, tracks) => Some((letter, tracks, name)),
                _ => None,
            });
        let Some((letter, tracks, name)) = claiming else {
            return alone;
        };
        let fitting: Vec<(std::path::PathBuf, String, u64)> = tracks
            .iter()
            .enumerate()
            .filter(|(_, (_, start))| start * 1000 < total)
            .map(|(i, (number, start))| {
                let end = tracks
                    .get(i + 1)
                    .map_or(total, |(_, next)| (next * 1000).min(total));
                (
                    dir.join(name).join(format!("{number:02}")),
                    format!("{letter}{album}-{number}"),
                    end - start * 1000,
                )
            })
            .collect();
        if fitting.is_empty() { alone } else { fitting }
    }
}

fn write_model_sheet(path: &Path, album: usize, sheet: &ModelSheet, spelling: usize) {
    match sheet {
        ModelSheet::None => {
            let _ = fs::remove_file(path);
        }
        ModelSheet::Garbage => fs::write(path, "not a sheet").unwrap(),
        ModelSheet::OtherFile => fs::write(
            path,
            "FILE \"elsewhere.wav\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
        )
        .unwrap(),
        ModelSheet::Tracks(letter, tracks) => {
            // The file's name as written elsewhere: other letter case, or the name it
            // had before it was converted.
            let name = ["image.wav", "IMAGE.WAV", "Image.Wav", "image.flac"][spelling % 4];
            let mut text = format!("FILE \"{name}\" WAVE\n");
            for (number, start) in tracks {
                text.push_str(&format!(
                    "TRACK {number:02} AUDIO\nTITLE \"{letter}{album}-{number}\"\nINDEX 01 00:{start:02}:00\n"
                ));
            }
            fs::write(path, text).unwrap();
        }
    }
}

/// The scan of CUE sheets and their files, driven through random changes: files that
/// get longer, shorter or go; sheets that change, break, move or go, one or two for a
/// file; tracks made favourites, put in a playlist, removed from the library; scans
/// that cannot finish (a part of the folder that cannot be read). After every scan
/// that finished, the library has to be exactly what the folders say: the tracks that
/// are there, each once, with the right lengths; nothing else available; nothing kept
/// that nobody refers to. Except what was removed from the library: that stays out,
/// until its file is opened by hand or is gone. And a scan right after it has to find
/// nothing to read.
///
/// All the while the music folder holds links that lead nowhere, and (but on Windows) a
/// directory the scan is not let into, with nothing of the library in it: that changes
/// none of the above.
#[test]
fn random_changes_to_sheets_and_files_leave_the_library_right() {
    // More seeds for a longer search: ONEUM_MODEL_SEEDS=2000 cargo test … random_changes
    let seeds = std::env::var("ONEUM_MODEL_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(24u64);
    for seed in 1..=seeds {
        sheet_model_run(seed, 90);
    }
}

fn sheet_model_run(seed: u64, steps: usize) {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut roll = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % n
    };
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("anchor.wav"), 1000, "Anchor", "Band", "Anchor");
    // A folder that can be made one the scan cannot read (as with an I/O error): a
    // scan that meets it concludes nothing. (Not by taking away the permission to
    // read it: a directory the scan is not let into is passed by, like the one below.
    // Nor by a link that cannot be followed: one that leads nowhere is passed by too.)
    let locked_dir = music.join("locked");
    fs::create_dir_all(&locked_dir).unwrap();
    // Links that lead nowhere: to nothing, and through a file. And a directory that is
    // closed to the scan from beginning to end.
    #[cfg(unix)]
    let _reopen = {
        let closed_dir = music.join("closed");
        fs::create_dir_all(&closed_dir).unwrap();
        fs::write(closed_dir.join("not ours"), b"x").unwrap();
        set_mode(&closed_dir, 0o000);
        RestorePermissions(vec![closed_dir])
    };
    link_to_folder(music.join("nothing/there"), music.join("dangling"));
    link_to_folder(
        music.join("anchor.wav/nowhere"),
        music.join("through a file"),
    );
    let (library, _) = env.open_scanned();
    let lock_dir = |on: bool| library.debug_fail_reading(&locked_dir, on);
    let playlist = library.create_playlist("Mix").unwrap();
    let mut albums = vec![
        ModelAlbum {
            audio_ms: None,
            sheets: [ModelSheet::None, ModelSheet::None],
        };
        2
    ];
    // The times that a sheet took over from the one before it.
    let mut kept_times = std::collections::HashSet::new();
    let mut locked = false;
    // Albums whose first sheet cannot be read for now: nothing of them changes then.
    let mut unreadable: [Option<Unreadable>; 2] = [None, None];
    // Whether the scan before this step could finish (the library is what it should be).
    let mut settled = true;
    // Whether only a scan of the whole music folder can bring the library up to date
    // (something outside the folder scanned last is still open).
    let mut whole_due = false;
    // What was removed from the library, by the path it was known by: scans leave it
    // out. It is forgotten when its file is opened, or (after a scan of everything
    // that finished) when its file, for a sheet's track the sheet, is not there.
    let mut removed: std::collections::HashSet<std::path::PathBuf> = Default::default();
    let forget_what_is_gone = |removed: &mut std::collections::HashSet<std::path::PathBuf>| {
        removed.retain(|path| {
            let is_sheet_track = path
                .parent()
                .is_some_and(|sheet| sheet.extension().is_some_and(|ext| ext == "cue"));
            let file = if is_sheet_track {
                path.parent().unwrap()
            } else {
                path
            };
            file.exists()
        });
    };
    let mut log: Vec<String> = Vec::new();
    for step in 0..steps {
        let a = roll(2) as usize;
        let dir = music.join(format!("A{a}"));
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("image.wav");
        let sheet_paths = [dir.join("image.cue"), dir.join("zz.cue")];
        let op = roll(16);
        if unreadable[a].is_some() && op <= 7 {
            continue;
        }
        // Changes to an album's files are followed by a scan of its folder alone, as the
        // folder watcher asks for, or by one of the whole music folder; everything else
        // by one of the whole music folder.
        let folder_only = matches!(op, 0..=7 | 14) && roll(2) == 0;
        match op {
            0..=2 => {
                let length = [0, 800, 1500, 3000, 5000, 8000][roll(6) as usize];
                if length == 0 {
                    let _ = fs::remove_file(&image);
                    albums[a].audio_ms = None;
                } else {
                    write_tagged_wav(&image, length as u32, &format!("W{a}"), "Band", "Live");
                    albums[a].audio_ms = Some(length);
                }
                log.push(format!("{step}: A{a} audio {length} ms"));
            }
            3..=6 => {
                // Mostly the first sheet; sometimes a second one for the same file.
                let which = usize::from(roll(4) == 0);
                let sheet = match roll(6) {
                    0 => ModelSheet::None,
                    1 => ModelSheet::Garbage,
                    2 => ModelSheet::OtherFile,
                    _ => {
                        let mut tracks = Vec::new();
                        let mut start = roll(3);
                        for number in 1..=1 + roll(4) as u32 {
                            tracks.push((number, start));
                            start += 1 + roll(3);
                        }
                        ModelSheet::Tracks(['T', 'Z'][which], tracks)
                    }
                };
                let path = &sheet_paths[which];
                let state = |meta: fs::Metadata| (meta.modified().unwrap(), meta.len());
                let before = fs::metadata(path).ok().map(state);
                write_model_sheet(path, a, &sheet, roll(6) as usize);
                if let Some((_, size)) = fs::metadata(path).ok().map(state) {
                    // Each with a time of its own (a sheet is known by it, and the clock of
                    // a Windows disk stands still for as long as a scan or two take), or
                    // with the time of the one before, once, where its size is another.
                    let own = Duration::from_secs(1_700_000_000 + step as u64);
                    let time = before
                        .filter(|(time, was)| *was != size && kept_times.insert(*time))
                        .map_or(std::time::UNIX_EPOCH + own, |(time, _)| time);
                    set_modified(path, time);
                }
                log.push(format!("{step}: A{a} sheet {which} {sheet:?}"));
                albums[a].sheets[which] = sheet;
            }
            7 => {
                // A sheet moves to the other name (if that is free).
                let from = roll(2) as usize;
                let to = 1 - from;
                if albums[a].sheets[from] != ModelSheet::None
                    && albums[a].sheets[to] == ModelSheet::None
                {
                    move_to(&sheet_paths[from], &sheet_paths[to]);
                    albums[a].sheets[to] =
                        std::mem::replace(&mut albums[a].sheets[from], ModelSheet::None);
                    log.push(format!("{step}: A{a} sheet {from} renamed to {to}"));
                }
            }
            8 => {
                locked = !locked;
                lock_dir(locked);
                log.push(format!("{step}: locked folder {locked}"));
            }
            15 => {
                // The album's file is opened (from the file manager, say): that gives
                // the tracks the folder stands for, and changes nothing in the library.
                // Of what was removed from the library, a file opened like this is in
                // again; the tracks of a sheet are not (they come back through
                // `restore_removed`), and stay out of what the opening gives.
                let all = albums[a].expected_at(a, &dir);
                let by_sheet = all.iter().any(|(path, _, _)| {
                    path.parent()
                        .is_some_and(|sheet| sheet.extension().is_some_and(|ext| ext == "cue"))
                });
                // (A sheet all of whose tracks were removed: opening its file is left
                // out of this model.)
                let none_left = all.iter().all(|(path, _, _)| removed.contains(path));
                if settled && albums[a].audio_ms.is_some() && !(by_sheet && none_left) {
                    let titles_of = |library: &Library| {
                        let mut all: Vec<(String, bool)> = library
                            .snapshot()
                            .tracks
                            .iter()
                            .map(|t| (t.title.clone(), t.available))
                            .collect();
                        all.sort();
                        all
                    };
                    let mut before = titles_of(&library);
                    let mut want: Vec<String> = Vec::new();
                    for (path, title, _) in all {
                        if by_sheet && removed.contains(&path) {
                            continue;
                        }
                        if removed.remove(&path) {
                            before.push((title.clone(), true));
                        }
                        want.push(title);
                    }
                    before.sort();
                    want.sort();
                    let opened = library.import_files(std::slice::from_ref(&image));
                    let mut got: Vec<String> = opened
                        .iter()
                        .filter_map(|id| library.track(*id))
                        .map(|t| t.title.clone())
                        .collect();
                    got.sort();
                    log.push(format!("{step}: A{a} file opened"));
                    let context = format!("seed {seed}, after:\n  {}", log.join("\n  "));
                    assert_eq!(got, want, "opened: {context}");
                    assert_eq!(
                        titles_of(&library),
                        before,
                        "opening changed more than what was removed of it: {context}"
                    );
                }
            }
            14 => {
                // The first sheet cannot be read for a while (and can again). Only from
                // a settled library: what an unfinished scan left open (a file not yet
                // handed over to its sheet's tracks) waits for the sheet to be readable.
                if matches!(albums[a].sheets[0], ModelSheet::Tracks(..))
                    && (settled || unreadable[a].is_some())
                {
                    if unreadable[a].take().is_none() {
                        let locked = Unreadable::new(&sheet_paths[0]);
                        // (Not for one who may read everything.)
                        if fs::read(&sheet_paths[0]).is_err() {
                            unreadable[a] = Some(locked);
                        }
                    }
                    let now = unreadable[a].is_some();
                    log.push(format!("{step}: A{a} sheet unreadable {now}"));
                }
            }
            op => {
                let mut tracks = library.snapshot().tracks.clone();
                tracks.sort_by(|x, y| x.path.cmp(&y.path));
                let Some(track) = tracks.get(roll(tracks.len().max(1) as u64) as usize) else {
                    continue;
                };
                match op {
                    9 | 10 => library.set_favorite(&[track.id], true).unwrap(),
                    11 => library.add_to_playlist(playlist, &[track.id]).unwrap(),
                    // (Not the anchor: with no file left that was known, the folder
                    // would come into doubt, which keeps what is missing on purpose.)
                    // (Nor a track of a sheet that cannot be read: it cannot be read
                    // back in until the sheet can.)
                    12 if track.title != "Anchor"
                        && !(0..2).any(|a| {
                            unreadable[a].is_some()
                                && track.path.starts_with(music.join(format!("A{a}")))
                        }) =>
                    {
                        library.remove_tracks(&[track.id]).unwrap();
                        removed.insert(track.path.clone());
                    }
                    12 => {}
                    _ => library.set_favorite(&[track.id], false).unwrap(),
                }
                log.push(format!("{step}: op {op} on {}", track.path.display()));
            }
        }

        // A scan that could not read the locked folder concludes nothing about what is
        // gone: what the library holds then is checked once a scan of everything can
        // finish. (A scan of an album's folder alone does not meet the locked folder.)
        let cannot_finish = locked;
        if folder_only && !whole_due {
            library.debug_rescan_dirs(std::slice::from_ref(&dir));
            wait_scan(&library);
            log.push(format!("{step}: (scan of A{a} alone)"));
        } else {
            rescan(&library);
            whole_due = cannot_finish;
            if !cannot_finish {
                forget_what_is_gone(&mut removed);
            }
        }
        settled = !whole_due;
        if whole_due {
            continue;
        }
        let mut expected: Vec<(String, u64)> = vec![("Anchor".into(), 1000)];
        for (a, album) in albums.iter().enumerate() {
            expected.extend(
                album
                    .expected_at(a, &music.join(format!("A{a}")))
                    .into_iter()
                    .filter(|(path, _, _)| !removed.contains(path))
                    .map(|(_, title, length)| (title, length)),
            );
        }
        expected.sort();
        let look = |library: &Library| {
            let snapshot = library.snapshot();
            let in_playlist: Vec<_> = library
                .playlist_items(playlist)
                .into_iter()
                .map(|item| item.track_id)
                .collect();
            let mut available: Vec<(String, u64)> = Vec::new();
            let mut orphans: Vec<String> = Vec::new();
            for track in &snapshot.tracks {
                // (What is kept of a sheet that cannot be read stays until it can be:
                // nothing is concluded about its tracks meanwhile.)
                let waits = (0..2).any(|a| {
                    unreadable[a].is_some() && track.path.starts_with(music.join(format!("A{a}")))
                });
                if track.available {
                    available.push((track.title.clone(), track.duration_ms));
                } else if !track.favorite && !in_playlist.contains(&track.id) && !waits {
                    orphans.push(track.path.display().to_string());
                }
            }
            available.sort();
            (available, orphans)
        };
        let (available, orphans) = look(&library);
        let context = || format!("seed {seed}, after:\n  {}", log.join("\n  "));
        assert_eq!(available, expected, "{}", context());
        assert!(
            orphans.is_empty(),
            "kept for nobody: {orphans:?}\n{}",
            context()
        );
        let reads = library.debug_tag_reads();
        rescan(&library);
        assert_eq!(
            library.debug_tag_reads(),
            reads,
            "read again: {}",
            context()
        );
        assert_eq!(look(&library).0, expected, "second scan: {}", context());
        forget_what_is_gone(&mut removed);
    }
}

/// The file a sheet's tracks now stand for leaves the library, and what the user gave
/// it goes to them: its places in playlists hold the album's tracks, in their order,
/// and if it was a favourite, they are.
#[test]
fn a_replaced_files_favourite_and_playlists_go_to_the_sheets_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    write_tagged_wav(
        &music.join("Other/song.wav"),
        1000,
        "Other",
        "Band",
        "Other",
    );
    let (library, _) = env.open_scanned();
    let whole = by_title(&library, "Whole");
    let other = by_title(&library, "Other");
    library.set_favorite(&[whole.id], true).unwrap();
    let playlist = library.create_playlist("Mix").unwrap();
    library
        .add_to_playlist(playlist, &[other.id, whole.id, other.id])
        .unwrap();

    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    rescan(&library);
    assert_eq!(
        titles(&library),
        ["One", "Other", "Two"],
        "the file is gone"
    );
    let (one, two) = (by_title(&library, "One"), by_title(&library, "Two"));
    assert!(one.favorite && two.favorite);
    let items: Vec<_> = library
        .playlist_items(playlist)
        .into_iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(items, [other.id, one.id, two.id, other.id]);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
}

/// Opening the audio file of a sheet in a music folder (from the file manager, say)
/// opens the sheet's tracks: the file is not added alone, which its scan would undo.
#[test]
fn an_opened_sheet_file_is_its_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    let image = music.join("Live/image.wav");
    write_tagged_wav(&image, 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    let tracks = [by_title(&library, "One").id, by_title(&library, "Two").id];
    assert_eq!(library.import_files(std::slice::from_ref(&image)), tracks);
    assert_eq!(titles(&library), ["One", "Two"]);
    // A playlist naming the file holds the tracks.
    let list = env.dir.path().join("live.m3u8");
    fs::write(&list, format!("{}\n", image.display())).unwrap();
    let imported = library.import_m3u8(&list).unwrap();
    assert_eq!(imported.matched, 2);
    assert!(imported.missing.is_empty());

    // Tracks kept while their file was away (they are in that playlist) are available
    // again when the file is opened, as a known file opened again is.
    let away = env.dir.path().join("image.wav");
    move_to(&image, &away);
    rescan(&library);
    assert!(!by_title(&library, "One").available);
    assert!(!by_title(&library, "Two").available);
    move_to(&away, &image);
    assert_eq!(library.import_files(std::slice::from_ref(&image)), tracks);
    for id in tracks {
        assert!(library.track(id).expect("kept").available);
    }
}

/// A playlist with tracks of a sheet in it, written out and read in again (on the same
/// computer): the same tracks, in their order. The sheet's tracks are written as the
/// paths the library knows them by.
#[test]
fn a_playlist_with_sheet_tracks_comes_back_as_it_was() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    write_tagged_wav(&music.join("single.wav"), 1000, "Single", "Band", "Singles");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    let ids = [
        by_title(&library, "Two").id,
        by_title(&library, "Single").id,
        by_title(&library, "One").id,
        by_title(&library, "Two").id,
    ];
    let playlist = library.create_playlist("Mix").unwrap();
    library.add_to_playlist(playlist, &ids).unwrap();
    let file = env.dir.path().join("mix.m3u8");
    assert_eq!(library.export_m3u8(playlist, &file).unwrap(), 4);
    let imported = library.import_m3u8(&file).unwrap();
    assert!(imported.missing.is_empty(), "{:?}", imported.missing);
    let back: Vec<_> = library
        .playlist_items(imported.playlist_id)
        .into_iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(back, ids);
    assert_eq!(titles(&library), ["One", "Single", "Two"], "nothing added");
}

/// A sheet that appears, changes and goes in a watched folder is followed without a
/// rescan being asked for: the folder watcher sees `.cue` files too.
#[test]
fn the_watcher_follows_a_sheet() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    write_tagged_wav(&music.join("other.wav"), 1000, "Other", "Band", "Other");
    let (library, _) = env.open_scanned();
    library.start_watching();
    // Give the event stream a moment to start before changing anything.
    std::thread::sleep(Duration::from_millis(1500));
    let sheet = music.join("Live/image.cue");
    let write = |second: &str| {
        fs::write(
            &sheet,
            format!(
                "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
                 \x20 TRACK 02 AUDIO\n    TITLE \"{second}\"\n    INDEX 01 00:01:00\n"
            ),
        )
        .unwrap();
    };
    write("Two");
    wait_until("the sheet's tracks", TIMEOUT, || {
        titles(&library) == ["One", "Other", "Two"]
    });
    write("Second");
    wait_until("the new title", TIMEOUT, || {
        titles(&library) == ["One", "Other", "Second"]
    });
    fs::remove_file(&sheet).unwrap();
    wait_until("the file alone again", TIMEOUT, || {
        titles(&library) == ["Other", "Whole"]
    });
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
}

/// A file that appears just as a folder begins to be watched (the system's event
/// stream is not running yet, and the scan that came with the folder is over) is not
/// missed: the folder is scanned once more shortly after.
#[test]
fn a_change_made_as_watching_begins_is_not_missed() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a/one.wav"), 500, "One", "Band", "A");
    let (library, _) = env.open_scanned();
    library.start_watching();
    write_tagged_wav(&music.join("a/two.wav"), 500, "Two", "Band", "A");
    wait_until("the file from before the watch was live", TIMEOUT, || {
        titles(&library) == ["One", "Two"]
    });
}

/// A folder that cannot be removed (the database is locked by another program, the
/// disk is full) stays a music folder with its tracks: the library does not forget in
/// memory what the database still holds. Once the database can be written, it goes.
#[test]
fn a_folder_that_cannot_be_removed_stays() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("a.wav"), 500, "A", "Band", "Album");
    write_tagged_wav(&music.join("b.wav"), 500, "B", "Band", "Album");
    let (library, root) = env.open_scanned();
    {
        // Another connection holds the write lock: nothing can be deleted.
        let other = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(library.remove_folder(root).is_err());
        other.execute_batch("ROLLBACK").unwrap();
    }
    assert_eq!(library.roots().len(), 1, "still a music folder");
    wait_scan(&library);
    assert_eq!(titles(&library), ["A", "B"]);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));
    // The same after a restart: memory and database agree.
    library.shutdown();
    let (reopened, _) = Library::open(env.paths()).unwrap();
    assert_eq!(reopened.roots().len(), 1);
    assert_eq!(titles(&reopened), ["A", "B"]);

    reopened.remove_folder(root).unwrap();
    assert!(reopened.roots().is_empty());
    assert!(titles(&reopened).is_empty());
}

/// Removing a folder that fails part of the way loses nothing: the folder is deleted
/// whole or not at all. (Deleted five hundred songs at a time, a failure at the last
/// song left the first five hundred gone; the scan that followed found the files
/// again, but as new songs, without their favourites and playlist entries.)
#[test]
fn a_folder_removal_that_fails_part_way_loses_nothing() {
    const SONGS: usize = 501;
    let env = TestEnv::new();
    let music = env.music();
    for n in 0..SONGS {
        write_tagged_wav(
            &music.join(format!("{n:03}.wav")),
            20,
            &format!("Song {n:03}"),
            "Band",
            "Album",
        );
    }
    let (library, root) = env.open_scanned();
    let ids: Vec<_> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    assert_eq!(ids.len(), SONGS);
    library.set_favorite(&ids, true).unwrap();
    let playlist = library.create_playlist("all of it").unwrap();
    library.add_to_playlist(playlist, &ids).unwrap();

    let favourites = |library: &Library| {
        library
            .snapshot()
            .tracks
            .iter()
            .filter(|t| t.favorite)
            .count()
    };
    // The deletion fails when it comes to the last song that is left.
    let other = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refuse_the_last BEFORE DELETE ON tracks \
             WHEN (SELECT COUNT(*) FROM tracks) <= 1 \
             BEGIN SELECT RAISE(ABORT, 'refused, as a full disk might'); END;",
        )
        .unwrap();
    assert!(library.remove_folder(root).is_err());
    assert_eq!(library.roots().len(), 1, "still a music folder");
    wait_scan(&library);
    assert_eq!(library.snapshot().tracks.len(), SONGS);
    assert_eq!(favourites(&library), SONGS, "favourites are kept");
    assert_eq!(
        library.playlist_items(playlist).len(),
        SONGS,
        "and so is the playlist"
    );
    let same: Vec<_> = library.snapshot().tracks.iter().map(|t| t.id).collect();
    assert_eq!(
        same, ids,
        "the songs are the ones that were there, not new ones"
    );
    // The same after a restart: memory and database agree.
    library.shutdown();
    let (reopened, _) = Library::open(env.paths()).unwrap();
    assert_eq!(reopened.snapshot().tracks.len(), SONGS);
    assert_eq!(favourites(&reopened), SONGS);
    assert_eq!(reopened.playlist_items(playlist).len(), SONGS);

    // Once it can be deleted, all of it goes.
    other.execute_batch("DROP TRIGGER refuse_the_last").unwrap();
    reopened.remove_folder(root).unwrap();
    assert!(reopened.roots().is_empty());
    assert!(reopened.snapshot().tracks.is_empty());
    assert!(reopened.playlist_items(playlist).is_empty());
}

/// A playlist with tracks of a sheet in it, read into a library that does not have the
/// music folder (a new library, another profile): the tracks are found through the
/// sheet, like files a playlist names. They are looked after like other individually
/// registered files: read again when the sheet changes, gone with it; and they become
/// the folder's own when the folder is added.
#[test]
fn a_playlist_with_sheet_tracks_is_read_into_an_empty_library() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    let sheet = music.join("Live/image.cue");
    let write = |second: &str| {
        fs::write(
            &sheet,
            format!(
                "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
                 \x20 TRACK 02 AUDIO\n    TITLE \"{second}\"\n    INDEX 01 00:01:00\n"
            ),
        )
        .unwrap();
    };
    write("Two");
    let list = env.dir.path().join("mix.m3u8");
    {
        let (library, _) = env.open_scanned();
        let playlist = library.create_playlist("Mix").unwrap();
        let ids = [by_title(&library, "Two").id, by_title(&library, "One").id];
        library.add_to_playlist(playlist, &ids).unwrap();
        assert_eq!(library.export_m3u8(playlist, &list).unwrap(), 2);
        library.shutdown();
    }

    // Another library, with no music folder.
    let other = TestEnv::new();
    let library = other.open();
    let imported = library.import_m3u8(&list).unwrap();
    assert!(imported.missing.is_empty(), "{:?}", imported.missing);
    assert_eq!(imported.matched, 2);
    assert_eq!(titles(&library), ["One", "Two"]);
    let order: Vec<String> = library
        .playlist_items(imported.playlist_id)
        .into_iter()
        .filter_map(|item| library.track(item.track_id))
        .map(|t| t.title.clone())
        .collect();
    assert_eq!(order, ["Two", "One"]);
    let one = by_title(&library, "One");
    assert!(one.available && one.root_id.is_none());
    assert_eq!(one.duration_ms, 1000);

    // Nothing to do while nothing changes; a changed sheet is read again; a sheet
    // that goes takes its tracks along (kept as unavailable: the playlist has them).
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "not read again");
    write("Second");
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Second"]);
    assert_eq!(by_title(&library, "One").id, one.id);
    let away = other.dir.path().join("image.cue");
    move_to(&sheet, &away);
    rescan(&library);
    assert!(library.snapshot().tracks.iter().all(|t| !t.available));
    move_to(&away, &sheet);
    rescan(&library);
    assert!(library.snapshot().tracks.iter().all(|t| t.available));

    // The folder becomes a music folder: the same tracks, now its own.
    library.add_folder(&music).unwrap();
    wait_scan(&library);
    assert_eq!(titles(&library), ["One", "Second"]);
    let adopted = by_title(&library, "One");
    assert_eq!(adopted.id, one.id);
    assert!(adopted.root_id.is_some());
}

/// A music folder that is removed takes the record of its sheets with it.
#[test]
fn removing_a_folder_forgets_its_sheets() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let (library, root) = env.open_scanned();
    let recorded = || library.kv_get("cue_sheets_read").unwrap_or_default();
    assert!(recorded().contains("image.cue"));
    library.remove_folder(root).unwrap();
    assert!(!recorded().contains("image.cue"), "{}", recorded());
}

/// A sheet's tracks are in the sheet's folder: with a file beside them of the same
/// album (no album artist, where the sheet names one) they are one album, in the
/// library's lists and when shuffling by album.
#[test]
fn a_sheet_and_a_file_beside_it_are_one_album() {
    use oneum::app::host::LibraryHost;
    use oneum::playback::PlayerHost;
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "PERFORMER \"Band\"\nTITLE \"Live\"\nFILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    write_wav(
        &music.join("Live/bonus.wav"),
        1000,
        &[("INAM", "Bonus"), ("IART", "Band"), ("IPRD", "Live")],
    );
    let (library, _) = env.open_scanned();
    let snapshot = library.snapshot();
    let bonus = by_title(&library, "Bonus");
    let one = by_title(&library, "One");
    assert!(bonus.album_artist.is_empty() && !one.album_artist.is_empty());
    assert_eq!(snapshot.albums().len(), 1, "one album");
    let host = LibraryHost::new(library.clone(), || {});
    assert!(host.has_track(one.id));
    assert!(!host.has_track(987_654));
    assert_eq!(host.album_of(one.id), host.album_of(bonus.id));
}

/// The cover beside a sheet is its tracks' artwork, and comes back when its cache file
/// is evicted (also when the sheet cannot be read then: the folder is the sheet's).
#[test]
fn a_sheets_folder_cover_is_regenerated() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    write_png(&music.join("Live/cover.png"), 50, 50);
    let sheet_path = music.join("Live/image.cue");
    fs::write(
        &sheet_path,
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let (library, _) = env.open_scanned();
    let art_id = by_title(&library, "One")
        .art_id
        .clone()
        .expect("the folder's cover");
    let path = library.art_path(&art_id);
    assert!(path.is_file());
    for sheet_readable in [true, false] {
        let _locked = (!sheet_readable).then(|| Unreadable::new(&sheet_path));
        fs::remove_file(&path).unwrap();
        assert!(library.load_art_rgba(&art_id, 96).is_none());
        wait_until("artwork regeneration", TIMEOUT, || path.is_file());
    }
}

/// A sheet that was edited by a program that keeps the file's time is read again where
/// its size tells of the edit, as an audio file is: one in a music folder, and one of
/// none (its track came in with a playlist). (Only the time was looked at: the old names
/// stayed for good.)
/// What an earlier version recorded of a sheet, without the size, still counts.
#[test]
fn a_sheet_edited_with_its_time_kept_is_read_again() {
    let env = TestEnv::new();
    let kept = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let write = |dir: &Path, title: &str| {
        let sheet = dir.join("image.cue");
        let text = format!(
            "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"{title}\"\n    INDEX 01 00:00:00\n"
        );
        fs::write(&sheet, text).unwrap();
        set_modified(&sheet, kept);
    };
    let (inside, outside) = (env.music().join("Live"), env.dir.path().join("Loose"));
    for (dir, title, ms) in [(&inside, "In", 1000), (&outside, "Out", 1200)] {
        write_tagged_wav(&dir.join("image.wav"), ms, "Whole", "Band", "Live");
        write(dir, title);
    }
    let (library, _) = env.open_scanned();
    assert_eq!(
        library.import_files(&[outside.join("image.cue/01")]).len(),
        1
    );
    rescan(&library);
    assert_eq!(titles(&library), ["In", "Out"]);
    let ids = ["In", "Out"].map(|title| by_title(&library, title).id);

    write(&inside, "Inside");
    write(&outside, "Outside");
    rescan(&library);
    assert_eq!(titles(&library), ["Inside", "Outside"]);
    assert_eq!(
        ["Inside", "Outside"].map(|title| by_title(&library, title).id),
        ids
    );
    let reads = library.debug_tag_reads();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), reads, "read once");
    drop(library);

    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    let key = "cue_sheets_read";
    let records: String = database
        .query_row("SELECT value FROM kv WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .unwrap();
    let mut records: Vec<(String, serde_json::Value)> = serde_json::from_str(&records).unwrap();
    assert_eq!(records.len(), 2);
    for (_, record) in &mut records {
        let size = record.as_object_mut().unwrap().remove("size");
        assert!(size.is_some_and(|size| size.is_u64()));
    }
    let records = serde_json::to_string(&records).unwrap();
    database
        .execute(
            "UPDATE kv SET value = ?1 WHERE key = ?2",
            [records.as_str(), key],
        )
        .unwrap();
    drop(database);
    let library = env.open();
    rescan(&library);
    assert_eq!(titles(&library), ["Inside", "Outside"]);
    assert_eq!(library.debug_tag_reads(), 0, "read already");
}

/// What was found out about a sheet's tracks (the file check here; the loudness
/// measurement the same way) stays when only names in the sheet change, and goes for a
/// track whose stretch of the file moves. Which sheets were read is kept across a
/// restart: an unchanged sheet is not read again then.
#[test]
fn a_sheet_edit_keeps_what_was_measured_of_unmoved_tracks() {
    let env = TestEnv::new();
    let music = env.music();
    write_tagged_wav(&music.join("Live/image.wav"), 6000, "Whole", "Band", "Live");
    let sheet_path = music.join("Live/image.cue");
    let sheet = |second_title: &str, third_start: &str| {
        format!(
            "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n\
             \x20 TRACK 02 AUDIO\n    TITLE \"{second_title}\"\n    INDEX 01 00:02:00\n\
             \x20 TRACK 03 AUDIO\n    TITLE \"Three\"\n    INDEX 01 {third_start}\n"
        )
    };
    fs::write(&sheet_path, sheet("Two", "00:04:00")).unwrap();
    {
        let (library, _) = env.open_scanned();
        assert_eq!(titles(&library), ["One", "Three", "Two"]);
        assert!(library.check_files());
        assert!(library.wait_for_checks(Duration::from_secs(60)));
        assert!(library.snapshot().tracks.iter().all(|t| t.check.is_some()));
        library.shutdown();
    }

    // Reopened: the sheet is known to be read, nothing is read again.
    let (library, _) = Library::open(env.paths()).unwrap();
    rescan(&library);
    assert_eq!(
        library.debug_tag_reads(),
        0,
        "nothing read again after a restart"
    );
    let one = by_title(&library, "One");

    // Only a title changes: the names are read again, the results stay.
    fs::write(&sheet_path, sheet("Second", "00:04:00")).unwrap();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 1, "the sheet's file read once");
    assert_eq!(titles(&library), ["One", "Second", "Three"]);
    assert!(
        library.snapshot().tracks.iter().all(|t| t.check.is_some()),
        "a title change keeps what was found out"
    );
    assert_eq!(by_title(&library, "One").mtime_ns, one.mtime_ns);

    // The third track starts later: tracks two and three have other stretches now.
    fs::write(&sheet_path, sheet("Second", "00:05:00")).unwrap();
    rescan(&library);
    assert!(
        by_title(&library, "One").check.is_some(),
        "track one did not move"
    );
    assert!(by_title(&library, "Second").check.is_none());
    assert!(by_title(&library, "Three").check.is_none());
}

/// An iPhone app's container is given another path when the app is updated or restored
/// from a backup, and the music in it moves with it. The library follows: the same
/// songs, with what is known about them, at the paths they have now; nothing is read
/// again, and what lies outside the container is left where it is.
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn a_library_follows_its_folder_when_that_moves() {
    use oneum::library::LibraryPaths;
    let dir = tempfile::tempdir().unwrap();
    let paths = |home: &Path| LibraryPaths {
        data_dir: home.join("Library/data"),
        cache_dir: home.join("Library/cache"),
    };
    let before = dir.path().join("Application/A");
    let music = before.join("Documents");
    write_tagged_wav(&music.join("Album/one.wav"), 1000, "One", "Band", "Album");
    write_tagged_wav(&music.join("Live/image.wav"), 3000, "Whole", "Band", "Live");
    fs::write(
        music.join("Live/image.cue"),
        "FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"First\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"Second\"\n    INDEX 01 00:01:00\n",
    )
    .unwrap();
    let outside = dir.path().join("elsewhere/loose.wav");
    write_tagged_wav(&outside, 1000, "Loose", "Band", "Singles");

    let (ids, playlist, loose) = {
        let (library, _) = Library::open_in_home(paths(&before), &before).unwrap();
        library.add_folder(&music).unwrap();
        wait_scan(&library);
        assert_eq!(
            library.import_files(std::slice::from_ref(&outside)).len(),
            1
        );
        assert_eq!(titles(&library), ["First", "Loose", "One", "Second"]);
        let ids: Vec<_> = ["One", "First", "Second", "Loose"]
            .iter()
            .map(|title| by_title(&library, title).id)
            .collect();
        library.set_favorite(&ids[..1], true).unwrap();
        let playlist = library.create_playlist("Mix").unwrap();
        library.add_to_playlist(playlist, &ids).unwrap();
        let loose = by_title(&library, "Loose").path.clone();
        library.shutdown();
        (ids, playlist, loose)
    };

    let after = dir.path().join("Application/B");
    move_to(&before, &after);
    let (library, _) = Library::open_in_home(paths(&after), &after).unwrap();
    // As it is opened, before anything is scanned: the songs are where the files are.
    let snapshot = library.snapshot();
    for (title, id) in ["One", "First", "Second", "Loose"].iter().zip(&ids) {
        let track = snapshot
            .get(*id)
            .unwrap_or_else(|| panic!("{title} is gone"));
        assert_eq!(&track.title, title);
        assert!(track.available, "{title} is not available");
        assert!(track.file().exists(), "{}", track.path.display());
    }
    assert!(snapshot.get(ids[0]).unwrap().path.starts_with(&after));
    assert_eq!(
        snapshot.get(ids[3]).unwrap().path,
        loose,
        "left where it is"
    );
    assert!(snapshot.get(ids[0]).unwrap().favorite);
    let roots = library.roots();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, after.join("Documents"));

    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 0, "nothing is read again");
    assert_eq!(titles(&library), ["First", "Loose", "One", "Second"]);
    let items: Vec<_> = library
        .playlist_items(playlist)
        .into_iter()
        .map(|item| item.track_id)
        .collect();
    assert_eq!(items, ids);

    // Opened again where it is: nothing to follow.
    library.shutdown();
    let (library, _) = Library::open_in_home(paths(&after), &after).unwrap();
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 0);
    assert_eq!(library.snapshot().len(), 4);
}

/// A music folder outside the app's own (one linked on an iPhone and found again by its
/// bookmark) that was renamed since the last run: the library is told where it was and
/// where it is, and keeps the songs with what is known about them. Nothing is read
/// again. A folder that is not one of the library's is not followed, and one whose new
/// place is a music folder already is left as it was.
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn a_library_follows_a_music_folder_that_was_moved() {
    use oneum::library::LibraryPaths;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("Application/A");
    let paths = || LibraryPaths {
        data_dir: home.join("Library/data"),
        cache_dir: home.join("Library/cache"),
    };
    let own = home.join("Documents");
    write_tagged_wav(&own.join("Album/one.wav"), 1000, "One", "Band", "Album");
    let linked = dir.path().join("Drive/Music");
    write_tagged_wav(&linked.join("Live/two.wav"), 1000, "Two", "Band", "Live");
    write_tagged_wav(
        &linked.join("Live/three.wav"),
        1000,
        "Three",
        "Band",
        "Live",
    );

    let ids = {
        let (library, _) = Library::open_in_home(paths(), &home).unwrap();
        library.add_folder(&own).unwrap();
        library.add_folder(&linked).unwrap();
        wait_scan(&library);
        assert_eq!(titles(&library), ["One", "Three", "Two"]);
        let ids: Vec<_> = ["One", "Two", "Three"]
            .iter()
            .map(|title| by_title(&library, title).id)
            .collect();
        library.set_favorite(&ids[1..2], true).unwrap();
        library.shutdown();
        ids
    };

    let renamed = dir.path().join("Drive/Records");
    move_to(&linked, &renamed);
    // A folder the library does not know is not followed (and does no harm).
    let moves = [
        (linked.clone(), renamed.clone()),
        (dir.path().join("Drive/Other"), dir.path().join("Drive/New")),
    ];
    let (library, _) = Library::open_following(paths(), Some(&home), &moves).unwrap();
    let snapshot = library.snapshot();
    for (title, id) in ["One", "Two", "Three"].iter().zip(&ids) {
        let track = snapshot
            .get(*id)
            .unwrap_or_else(|| panic!("{title} is gone"));
        assert_eq!(&track.title, title);
        assert!(track.file().exists(), "{}", track.path.display());
    }
    assert!(snapshot.get(ids[1]).unwrap().path.starts_with(&renamed));
    assert!(snapshot.get(ids[1]).unwrap().favorite);
    assert!(snapshot.get(ids[0]).unwrap().path.starts_with(&own));
    let mut roots: Vec<_> = library.roots().into_iter().map(|root| root.path).collect();
    roots.sort();
    let mut expected = vec![own.clone(), renamed.clone()];
    expected.sort();
    assert_eq!(roots, expected);
    rescan(&library);
    assert_eq!(library.debug_tag_reads(), 0, "nothing is read again");
    assert_eq!(titles(&library), ["One", "Three", "Two"]);
    library.shutdown();

    // While the library is open (its drive was away when the app started, and it had
    // been renamed there): the same, and what was removed from it stays removed.
    let (library, _) = Library::open_following(paths(), Some(&home), &[]).unwrap();
    rescan(&library);
    let three = by_title(&library, "Three").id;
    library.remove_tracks(&[three]).unwrap();
    assert_eq!(titles(&library), ["One", "Two"]);
    let again = dir.path().join("Drive/Sounds");
    move_to(&renamed, &again);
    rescan(&library);
    assert!(!library.snapshot().get(ids[1]).unwrap().available);
    // Not a folder of the library, nothing there, or another folder's place.
    for (was, now) in [
        (&linked, &again),
        (&renamed, &dir.path().join("Drive/Nowhere")),
        (&renamed, &own),
        (&renamed, &own.join("Album")),
        (&renamed, &home),
    ] {
        assert!(library.follow_folder(was, now).is_err(), "{was:?} {now:?}");
    }
    // (An album without an album artist is told by its folder: its key is another one
    // now, and what is pinned by it has to be told.)
    let before = library.snapshot().get(ids[1]).unwrap().album_key;
    assert_eq!(albums_gone(&library), []);
    library.follow_folder(&renamed, &again).unwrap();
    let now = library.snapshot().get(ids[1]).unwrap().album_key;
    assert_ne!(before, now);
    assert_eq!(albums_gone(&library), [(before, now)]);
    wait_scan(&library);
    let two = library
        .snapshot()
        .get(ids[1])
        .cloned()
        .expect("Two is gone");
    assert!(two.available && two.favorite, "{two:?}");
    assert!(two.path.starts_with(&again), "{}", two.path.display());
    assert_eq!(titles(&library), ["One", "Two"], "a removed song came back");
    let mut roots: Vec<_> = library.roots().into_iter().map(|root| root.path).collect();
    roots.sort();
    let mut expected = vec![own.clone(), again.clone()];
    expected.sort();
    assert_eq!(roots, expected);
    assert!(library.roots().iter().all(|root| root.online));
    assert_eq!(library.debug_tag_reads(), 0, "nothing is read again");
    library.shutdown();
    // The next run finds it there.
    let (library, _) = Library::open_following(paths(), Some(&home), &[]).unwrap();
    rescan(&library);
    assert_eq!(titles(&library), ["One", "Two"]);
    assert!(library.snapshot().get(ids[1]).unwrap().available);
    assert_eq!(library.debug_tag_reads(), 0, "nothing is read again");
    library.shutdown();
    let renamed = again;

    // Its new place is a music folder already: it cannot be followed there, and the
    // library opens as it was.
    let (library, _) =
        Library::open_following(paths(), Some(&home), &[(renamed.clone(), own.clone())]).unwrap();
    let mut roots: Vec<_> = library.roots().into_iter().map(|root| root.path).collect();
    roots.sort();
    assert_eq!(roots, expected);
    assert_eq!(library.snapshot().len(), 2);
}

/// The music folder of a drive, renamed while the library is open.
#[cfg(unix)]
fn a_renamed_folder(env: &TestEnv) -> (PathBuf, PathBuf) {
    let (linked, renamed) = (
        env.dir.path().join("Drive/Music"),
        env.dir.path().join("Drive/Records"),
    );
    for (number, title) in ["One", "Two"].into_iter().enumerate() {
        let song = linked.join(format!("Live/{number}.wav"));
        write_tagged_wav(&song, 1000, title, "Band", "Live");
    }
    (linked, renamed)
}

/// A song was opened from the new place of a music folder (from the system's file
/// manager) before the library followed the folder there: the library follows it all
/// the same, and the two are one song, with what was done with either. (The database
/// has one row for a file: the folder could not be followed, was added as another one,
/// and what the listener had removed from it was back.)
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn a_moved_folder_is_followed_though_a_song_was_opened_at_its_new_place() {
    let env = TestEnv::new();
    let (linked, renamed) = a_renamed_folder(&env);
    let library = env.open();
    library.add_folder(&linked).unwrap();
    wait_scan(&library);
    let ids = ["One", "Two"].map(|title| by_title(&library, title).id);
    library.set_favorite(&ids, true).unwrap();
    library.remove_tracks(&ids[1..]).unwrap();

    move_to(&linked, &renamed);
    // (On a Mac the folder of the test is spelled otherwise than the system does it:
    // the opened song has the system's spelling.)
    let opened = library.import_files(&[renamed.join("Live/0.wav")]);
    assert_eq!(opened.len(), 1);
    assert_ne!(
        opened[0], ids[0],
        "a song of its own until the folder is followed"
    );
    library.set_rating(&opened, 4).unwrap();
    let playlist = library.create_playlist("Mix").unwrap();
    library.add_to_playlist(playlist, &opened).unwrap();

    library.follow_folder(&linked, &renamed).unwrap();
    wait_scan(&library);
    assert_eq!(titles(&library), ["One"], "a removed song came back");
    let song = library.snapshot().get(ids[0]).cloned().unwrap();
    assert!(
        song.available && song.favorite && song.rating == 4,
        "{song:?}"
    );
    assert!(song.path.starts_with(&renamed));
    assert_eq!(library.merged_into(opened[0]), Some(ids[0]));
    let items = library.playlist_items(playlist);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].track_id, ids[0]);
    let roots: Vec<_> = library.roots().into_iter().map(|root| root.path).collect();
    assert_eq!(roots, [renamed]);
}

/// A moved music folder is followed as a whole or not at all: where the database does
/// not take a part of it, the folder is still where it was, in the database and in
/// what is shown, and can be followed once the database takes it. (The paths stayed
/// written when the albums' keys could not be: the library looked for the songs where
/// they were, and could not add the folder where they are.)
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn a_moved_folder_is_followed_as_a_whole_or_not_at_all() {
    let env = TestEnv::new();
    let (linked, renamed) = a_renamed_folder(&env);
    let library = env.open();
    library.add_folder(&linked).unwrap();
    wait_scan(&library);
    let id = by_title(&library, "One").id;
    move_to(&linked, &renamed);

    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_keys BEFORE UPDATE OF album_key ON tracks \
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
    assert!(library.follow_folder(&linked, &renamed).is_err());
    let root: Vec<u8> = database
        .query_row("SELECT path FROM roots", [], |row| row.get(0))
        .unwrap();
    assert_eq!(root, linked.to_str().unwrap().as_bytes());
    assert!(
        library
            .snapshot()
            .get(id)
            .unwrap()
            .path
            .starts_with(&linked)
    );
    assert_eq!(albums_gone(&library), []);

    database.execute_batch("DROP TRIGGER fail_keys").unwrap();
    library.follow_folder(&linked, &renamed).unwrap();
    wait_scan(&library);
    assert!(
        library
            .snapshot()
            .get(id)
            .unwrap()
            .path
            .starts_with(&renamed)
    );
    assert!(library.snapshot().get(id).unwrap().available);
    assert_eq!(albums_gone(&library).len(), 1);
}

/// Of the files that were opened, those that are no music are told apart from those
/// that are and could not be stored: a copy the app made for itself is deleted for the
/// first reason only.
#[test]
fn a_file_that_could_not_be_stored_is_not_taken_for_one_that_is_no_music() {
    let env = TestEnv::new();
    let library = env.open();
    let (song, noise) = (env.music().join("song.wav"), env.music().join("noise.wav"));
    write_tagged_wav(&song, 1000, "Song", "Band", "Album");
    fs::write(&noise, b"this is not music at all").unwrap();
    let files = [song.clone(), noise.clone(), env.music().join("text.txt")];
    fs::write(&files[2], b"words").unwrap();

    let database = rusqlite::Connection::open(env.paths().data_dir.join("library.db")).unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_songs BEFORE INSERT ON tracks \
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
    let taken = library.import_paths(&files);
    assert!(taken.iter().all(Vec::is_empty));
    assert!(!library.not_music(&files, &taken).contains(&song));

    database.execute_batch("DROP TRIGGER fail_songs").unwrap();
    let taken = library.import_paths(&files);
    assert_eq!(taken[0].len(), 1);
    assert_eq!(library.not_music(&files, &taken), files[1..]);
}

/// A music folder that was renamed while the app did not run is followed as the library
/// is opened, also where the library itself lies in no folder that moves (a Mac app in
/// the sandbox, which finds its linked folders by their bookmarks as a phone does).
/// (It was not told of them there: the folder was added a second time, and every file
/// read again.)
/// (Only the systems that hand a folder over by a bookmark, or move an app's own, need
/// this, and their paths are told apart by "/".)
#[cfg(unix)]
#[test]
fn a_moved_folder_is_followed_as_the_library_is_opened() {
    let env = TestEnv::new();
    let (linked, renamed) = a_renamed_folder(&env);
    let library = env.open();
    library.add_folder(&linked).unwrap();
    wait_scan(&library);
    let id = by_title(&library, "One").id;
    library.set_favorite(&[id], true).unwrap();
    library.shutdown();
    move_to(&linked, &renamed);

    let moved = [(linked, renamed.clone())];
    let (library, report) = Library::open_following(env.paths(), None, &moved).unwrap();
    assert_eq!(report.album_keys_changed.len(), 1);
    rescan(&library);
    let song = library.snapshot().get(id).cloned().unwrap();
    assert!(song.available && song.favorite && song.path.starts_with(&renamed));
    assert_eq!(titles(&library), ["One", "Two"]);
    let roots: Vec<_> = library.roots().into_iter().map(|root| root.path).collect();
    assert_eq!(roots, [renamed]);
    assert_eq!(library.debug_tag_reads(), 0, "nothing is read again");
}
