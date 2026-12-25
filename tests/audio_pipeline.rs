//! Offline verification of the decode → feed → renderer path (no audio device involved).
//! Fixtures are synthesized by `scripts/gen-fixtures.sh`.
mod net_support;

use oneum::audio::decoder::TrackDecoder;
use oneum::audio::render::Renderer;
use oneum::audio::{
    Engine, EngineEvent, NextSlot, NextTrack, OutputSettings, PlaybackErrorKind, ReplayGainMode,
    ReplayGainSettings, TrackRequest,
};
use oneum::model::ReplayGainTags;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const BLOCK: usize = 512;
/// Frames affected by the fade-in at the start of every feed.
const FADE_GUARD: usize = 400;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures")).join(name)
}

fn request(item_id: u64, name: &str) -> TrackRequest {
    TrackRequest {
        item_id,
        track_id: item_id as i64,
        path: fixture(name),
        replaygain: ReplayGainTags::default(),
        crossfade_ms: 0,
    }
}

/// Decodes a whole file directly (reference data).
fn decode_all(name: &str) -> (u32, usize, Vec<f32>) {
    let mut dec = TrackDecoder::open(&fixture(name)).expect("fixture opens");
    let info = dec.info().clone();
    let mut all = Vec::new();
    let mut buf = Vec::new();
    while dec.next(&mut buf).expect("fixture decodes") {
        all.extend_from_slice(&buf);
    }
    (info.sample_rate, info.channels, all)
}

struct Played {
    /// Interleaved stereo frames that the renderer actually consumed from feeds.
    pcm: Vec<f32>,
    events: Vec<EngineEvent>,
    underruns: u64,
    /// Frames the peak limiter turned down.
    limited: u64,
}

impl Played {
    fn frames(&self) -> usize {
        self.pcm.len() / 2
    }
    fn left(&self) -> Vec<f32> {
        self.pcm.as_chunks::<2>().0.iter().map(|f| f[0]).collect()
    }
    fn started(&self) -> Vec<(u64, u64)> {
        self.events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::TrackStarted {
                    item_id, at_frame, ..
                } => Some((*item_id, *at_frame)),
                _ => None,
            })
            .collect()
    }
    fn failures(&self) -> Vec<(u64, PlaybackErrorKind)> {
        self.events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::TrackFailed { item_id, error, .. } => {
                    Some((*item_id, error.kind.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

/// Pulls audio like an output callback would, but never faster than the decoder
/// produces it, so the result is deterministic. Stops when the feed has drained.
fn pump(
    engine: &mut Engine,
    renderer: &mut Renderer,
    queue: &[TrackRequest],
    slot: &NextSlot,
) -> Played {
    let mut pcm = Vec::new();
    let mut events = Vec::new();
    let mut out = vec![0f32; BLOCK * 2];
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut drained = false;
    while !drained {
        assert!(
            Instant::now() < deadline,
            "playback did not finish; events so far: {events:?}"
        );
        let mut new_events = Vec::new();
        engine.poll(&mut new_events);
        for e in &new_events {
            match e {
                EngineEvent::TrackStarted { item_id, .. } => {
                    // Announce what follows this item, as the player does. (Not taken
                    // when the decode thread is at the item after it by now.)
                    let pos = queue.iter().position(|r| r.item_id == *item_id);
                    let next = pos.and_then(|p| queue.get(p + 1)).cloned();
                    slot.set_after(*item_id, next.map_or(NextTrack::End, NextTrack::Track));
                }
                EngineEvent::Drained { .. } => drained = true,
                _ => {}
            }
        }
        events.extend(new_events);
        match engine.active_buffered() {
            Some((avail, finished)) if avail >= BLOCK as u64 || finished => {
                let (epoch_before, before) = engine.shared().position();
                renderer.render(&mut out, 2);
                let (epoch_after, after) = engine.shared().position();
                if epoch_after == epoch_before {
                    let consumed = (after.saturating_sub(before) as usize).min(BLOCK);
                    pcm.extend_from_slice(&out[..consumed * 2]);
                } else {
                    // The renderer switched feeds inside this block: keep only the new feed's frames.
                    pcm.clear();
                    let consumed = (after as usize).min(BLOCK);
                    pcm.extend_from_slice(&out[(BLOCK - consumed) * 2..]);
                }
            }
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    Played {
        pcm,
        events,
        underruns: engine.underruns(),
        limited: engine.limited_frames(),
    }
}

fn play_at(
    names: &[&str],
    rate: u32,
    start_ms: u64,
    rg: ReplayGainSettings,
    tags: ReplayGainTags,
    volume: f32,
) -> Played {
    let (mut engine, mut renderer) = Engine::new_offline(rate, volume, rg);
    let queue: Vec<TrackRequest> = names
        .iter()
        .enumerate()
        .map(|(i, n)| TrackRequest {
            replaygain: tags,
            crossfade_ms: 0,
            ..request(i as u64 + 1, n)
        })
        .collect();
    let slot = NextSlot::new();
    slot.set(
        queue
            .get(1)
            .cloned()
            .map_or(NextTrack::End, NextTrack::Track),
    );
    engine
        .start_feed(queue[0].clone(), start_ms, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

/// Like [`play_at`] with defaults, but with memory playback switched on.
fn play_from_memory(names: &[&str], rate: u32, start_ms: u64) -> Played {
    let (mut engine, mut renderer) = Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
    engine.set_output_settings(OutputSettings {
        memory_playback: true,
        ..OutputSettings::default()
    });
    let queue: Vec<TrackRequest> = names
        .iter()
        .enumerate()
        .map(|(i, n)| request(i as u64 + 1, n))
        .collect();
    let slot = NextSlot::new();
    slot.set(
        queue
            .get(1)
            .cloned()
            .map_or(NextTrack::End, NextTrack::Track),
    );
    engine
        .start_feed(queue[0].clone(), start_ms, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

fn play(names: &[&str], rate: u32) -> Played {
    play_at(
        names,
        rate,
        0,
        ReplayGainSettings::default(),
        ReplayGainTags::default(),
        1.0,
    )
}

fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).fold(0f32, |m, (x, y)| m.max((x - y).abs()))
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// Peak amplitude of the fixture tones (ffmpeg's mono→stereo up-mix applies −3 dB to 0.5).
const AMP: f32 = std::f32::consts::FRAC_1_SQRT_2 * 0.5;
/// RMS of a sine with peak `AMP`.
const TONE_RMS: f32 = 0.25;

/// The fixture tone: 441 Hz at 44.1 kHz (period of exactly 100 samples).
fn reference_tone(frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|n| AMP * (std::f32::consts::TAU * 441.0 * n as f32 / 44_100.0).sin())
        .collect()
}

#[test]
fn lossless_formats_decode_to_identical_samples() {
    let (rate, ch, wav) = decode_all("gap_a.wav");
    assert_eq!((rate, ch, wav.len() / 2), (44_100, 2, 44_100));
    for name in ["gap_a.flac", "gap_a.alac.m4a", "gap_a.aiff"] {
        let (r, c, pcm) = decode_all(name);
        assert_eq!((r, c), (44_100, 2), "{name}");
        assert_eq!(pcm.len(), wav.len(), "{name} frame count");
        assert_eq!(
            max_abs_diff(&pcm, &wav),
            0.0,
            "{name} must be sample-identical to the WAV"
        );
    }
}

/// WavPack is lossless: what it decodes to is what was packed, sample for sample
/// (16 bits in stereo and in mono, 24 bits at 96 kHz).
#[test]
fn wavpack_decodes_to_the_samples_that_were_packed() {
    for (packed, original) in [
        ("gap_a.wv", "gap_a.wav"),
        ("gap_b.wv", "gap_b.wav"),
        ("tone_mono.wv", "tone_mono.wav"),
        ("tone_96k_24bit.wv", "tone_96k_24bit.flac"),
    ] {
        let (rate, channels, pcm) = decode_all(packed);
        let (r, c, expected) = decode_all(original);
        assert_eq!((rate, channels), (r, c), "{packed}");
        assert_eq!(pcm.len(), expected.len(), "{packed} frame count");
        assert_eq!(
            max_abs_diff(&pcm, &expected),
            0.0,
            "{packed} must be sample-identical to {original}"
        );
        let dec = TrackDecoder::open(&fixture(packed)).expect("opens");
        assert_eq!(dec.info().codec, "wavpack");
        assert_eq!(
            dec.info().total_frames,
            Some((expected.len() / channels) as u64),
            "{packed} states its length"
        );
    }
}

/// A position in a WavPack file is found exactly: what comes after a seek is the
/// file from that frame on.
#[test]
fn wavpack_seeks_to_the_frame() {
    let (_, _, whole) = decode_all("gap_a.wv");
    let mut dec = TrackDecoder::open(&fixture("gap_a.wv")).expect("opens");
    let mut buf = Vec::new();
    for frame in [30_000u64, 0, 44_099, 22_050, 1] {
        dec.seek(frame).expect("seeks");
        let mut rest = Vec::new();
        while dec.next(&mut buf).expect("decodes") {
            rest.extend_from_slice(&buf);
        }
        assert_eq!(rest, whole[frame as usize * 2..], "from frame {frame}");
    }
    // Past the end there is nothing.
    dec.seek(50_000).expect("seeks");
    assert!(!dec.next(&mut buf).expect("decodes"));
}

/// A stereo IMA ADPCM WAV of `blocks` blocks: 1017 frames each, of whatever sound the
/// noise in them comes to.
fn write_ima_adpcm(path: &std::path::Path, rate: u32, blocks: usize) {
    const BLOCK: usize = 1024;
    const FRAMES: u32 = 1017;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut data = Vec::with_capacity(blocks * BLOCK);
    for _ in 0..blocks {
        // The block's head: each channel's first sample and how large its steps are.
        for _ in 0..2 {
            data.extend_from_slice(&[0, 0, 20, 0]);
        }
        for _ in 8..BLOCK {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            data.push(state as u8);
        }
    }
    let mut bytes = Vec::with_capacity(60 + data.len());
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(52 + data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&20u32.to_le_bytes());
    bytes.extend_from_slice(&0x11u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate / FRAMES * BLOCK as u32).to_le_bytes());
    bytes.extend_from_slice(&(BLOCK as u16).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&(FRAMES as u16).to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&data);
    std::fs::write(path, bytes).expect("wav written");
}

/// A place in an ADPCM WAV is found: what comes after a seek is the file from that
/// frame on. (The song ended at once wherever it was sought: the reader takes the
/// frame it is asked for as the number of a block, and a block holds a thousand.)
#[test]
fn a_place_in_an_adpcm_file_is_found() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("speech.wav");
    write_ima_adpcm(&path, 22_050, 2_500);
    let whole = decode_path(&path);
    let frames = whole.len() as u64 / 2;
    assert_eq!(frames, 2_500 * 1_017);
    for frame in [
        0,
        1,
        1_016,
        1_017,
        1_152,
        30_000,
        1_171_584,
        1_171_583,
        1_300_000,
        frames - 1,
        frames,
    ] {
        let rest = decode_from(&path, frame).expect("seeks");
        assert_eq!(rest.len(), whole.len() - frame as usize * 2, "from {frame}");
        assert!(rest == whole[frame as usize * 2..], "from frame {frame}");
    }
}

/// A 24-bit stereo FLAC at 96 kHz of noise, in frames of `block` samples kept as they
/// are (as an encoder keeps what does not compress), followed by `after` bytes of
/// something else. What it holds, to compare with.
fn write_flac_of_noise(path: &std::path::Path, blocks: u32, block: u16, after: usize) -> Vec<f32> {
    let crc = |bytes: &[u8], bits: u32, poly: u32| {
        let top = 1u32 << (bits - 1);
        bytes.iter().fold(0u32, |crc, byte| {
            (0..8).fold(crc ^ (u32::from(*byte) << (bits - 8)), |crc, _| {
                let next = crc << 1;
                let turned = if crc & top != 0 { next ^ poly } else { next };
                turned & (top | (top - 1))
            })
        })
    };
    let mut bytes = b"fLaC\x80\0\0\x22".to_vec();
    bytes.extend_from_slice(&block.to_be_bytes());
    bytes.extend_from_slice(&block.to_be_bytes());
    bytes.extend_from_slice(&[0; 6]);
    // The rate (20 bits), the channels less one (3), the bits less one (5), the
    // length (36); and no checksum of the sound.
    let frames = u64::from(blocks) * u64::from(block);
    let packed = (96_000u64 << 44) | (1 << 41) | (23 << 36) | frames;
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0; 16]);
    let (mut state, mut pcm) = (0x9E37_79B9_7F4A_7C15u64, Vec::new());
    for number in 0..blocks {
        assert!(number < 128, "one byte holds the number");
        let begins = bytes.len();
        // A length of its own (16 bits), 96 kHz, left and right, 24 bits.
        bytes.extend_from_slice(&[0xFF, 0xF8, 0x7B, 0x1C, number as u8]);
        bytes.extend_from_slice(&(block - 1).to_be_bytes());
        let check = crc(&bytes[begins..], 8, 0x07);
        bytes.push(check as u8);
        let mut sides = [Vec::new(), Vec::new()];
        for side in &mut sides {
            bytes.push(0x02);
            for _ in 0..block {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let sample = (state as i32) >> 9;
                bytes.extend_from_slice(&sample.to_be_bytes()[1..]);
                side.push(sample as f32 / 8_388_608.0);
            }
        }
        for (left, right) in sides[0].iter().zip(&sides[1]) {
            pcm.extend_from_slice(&[*left, *right]);
        }
        let check = crc(&bytes[begins..], 16, 0x8005);
        bytes.extend_from_slice(&(check as u16).to_be_bytes());
    }
    bytes.resize(bytes.len() + after, 0);
    std::fs::write(path, bytes).expect("flac written");
    pcm
}

/// Every place in a FLAC file is found, those in its last frame too. (The reader
/// halves the file until it is near the place. Where a half began in the last frame,
/// it found no frame after that and said the file had ended: the song ended there.
/// That took the end of songs in high resolution, whose frames are large, all of a
/// sound of one frame, and the more the longer what follows the music is.)
#[test]
fn a_place_in_the_last_frame_of_a_flac_file_is_found() {
    let dir = tempfile::tempdir().expect("temp dir");
    for (blocks, block, after) in [
        (1, 4_096, 0),
        (2, 4_096, 0),
        (40, 4_096, 0),
        (40, 4_096, 300_000),
        (3, 65_535, 0),
    ] {
        let what = format!("{blocks} frames of {block} and {after} bytes");
        let path = dir.path().join("noise.flac");
        let pcm = write_flac_of_noise(&path, blocks, block, after);
        assert!(
            decode_path(&path) == pcm,
            "{what}: decodes to what it holds"
        );
        let frames = pcm.len() as u64 / 2;
        let block = u64::from(block);
        for frame in [
            0,
            1,
            block - 1,
            frames / 2,
            frames.saturating_sub(3 * block),
            frames.saturating_sub(block + 1),
            frames - block,
            frames - 1,
        ] {
            let rest = decode_from(&path, frame).expect("seeks");
            assert_eq!(
                rest.len() as u64 / 2,
                frames - frame,
                "{what}: what is left from {frame} of {frames}"
            );
            assert!(rest == pcm[frame as usize * 2..], "{what}: from {frame}");
        }
        assert_eq!(decode_from(&path, frames).expect("seeks"), [0f32; 0]);
    }
}

/// A FLAC of two channels in 32 bits is decoded to the last bit, as the checksum in it
/// proves, however its frames store the two. (Where they store the difference, which
/// takes a bit more, the decoder it was given to made noise of it.)
#[test]
fn a_flac_in_32_bits_is_decoded_to_the_last_bit() {
    let path = fixture("tone_32bit.flac");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let check = oneum::audio::check::check_file(&path, &cancel)
        .expect("checks")
        .expect("a result");
    assert_eq!(check.verdict, oneum::model::CheckVerdict::Verified);
    let whole = decode_path(&path);
    assert_eq!(whole.len(), 4_096 * 2);
    // Its last quarter: a loud sound, and the same upside down.
    for frame in &whole.as_chunks::<2>().0[3_072..] {
        assert!(frame[0].abs() > 0.99 && frame[0] == -frame[1], "{frame:?}");
    }
    for frame in [1, 511, 512, 3_000, 4_095] {
        let rest = decode_from(&path, frame).expect("seeks");
        assert!(rest == whole[frame as usize * 2..], "from {frame}");
    }
}

/// Opus is always 48 kHz. What the file says about its start (the pre-skip) and its
/// end is taken out: a second of tone is a second of tone, close to the original.
#[test]
fn opus_decodes_to_the_length_that_was_encoded() {
    let (rate, channels, pcm) = decode_all("gap_a.opus");
    assert_eq!((rate, channels), (48_000, 2));
    assert_eq!(
        pcm.len() / 2,
        48_000,
        "exactly the frames that were encoded"
    );
    let dec = TrackDecoder::open(&fixture("gap_a.opus")).expect("opens");
    assert_eq!(dec.info().codec, "opus");
    assert_eq!(dec.info().total_frames, Some(48_000));
    let left: Vec<f32> = pcm.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
    let reference: Vec<f32> = (0..48_000)
        .map(|n| AMP * (std::f32::consts::TAU * 480.0 * n as f32 / 48_000.0).sin())
        .collect();
    // After the first milliseconds (the codec starts from silence).
    let err = max_abs_diff(&left[2_400..], &reference[2_400..]);
    assert!(
        err < 0.02,
        "deviation from the tone that was encoded: {err}"
    );
    println!("REPORT gap_a.opus: frames=48000, max_error_vs_tone={err:.4}");
}

/// Two halves of a continuous tone as Opus files, played one after the other: no
/// frame added or lost, no step and no dip where they meet.
#[test]
fn gapless_opus_has_no_added_silence_or_discontinuity() {
    let played = play(&["gap_a.opus", "gap_b.opus"], 48_000);
    assert_eq!(played.underruns, 0);
    assert_eq!(
        played.frames(),
        96_000,
        "exactly the original number of frames"
    );
    assert_eq!(played.started(), vec![(1, 0), (2, 48_000)]);
    let left = played.left();
    let reference: Vec<f32> = (0..96_000)
        .map(|n| AMP * (std::f32::consts::TAU * 480.0 * n as f32 / 48_000.0).sin())
        .collect();
    let window = 47_000..49_000;
    let err = max_abs_diff(&left[window.clone()], &reference[window.clone()]);
    assert!(
        err < 0.05,
        "deviation from the continuous tone near the boundary: {err}"
    );
    // The tone's own slope allows AMP·2π·480/48000 ≈ 0.022 from sample to sample.
    let max_step = left[window]
        .windows(2)
        .fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
    assert!(
        max_step < 0.03,
        "largest step near the boundary: {max_step}"
    );
    let boundary_rms = rms(&left[47_900..48_100]);
    assert!(
        (boundary_rms - TONE_RMS).abs() < 0.01,
        "RMS across the boundary: {boundary_rms}"
    );
    println!(
        "REPORT gap_a.opus+gap_b.opus: total_frames=96000, max_error_vs_tone={err:.4}, max_step={max_step:.4}, boundary_rms={boundary_rms:.4}"
    );
}

#[test]
fn gapless_lossless_pairs_reproduce_the_continuous_signal() {
    let (_, _, a) = decode_all("gap_a.wav");
    let (_, _, b) = decode_all("gap_b.wav");
    let expected: Vec<f32> = a.iter().chain(b.iter()).copied().collect();
    for (first, second) in [
        ("gap_a.wav", "gap_b.wav"),
        ("gap_a.flac", "gap_b.flac"),
        ("gap_a.alac.m4a", "gap_b.alac.m4a"),
        ("gap_a.aiff", "gap_b.aiff"),
        ("gap_a.wv", "gap_b.wv"),
        ("gap_a.flac", "gap_b.wav"),
    ] {
        let played = play(&[first, second], 44_100);
        assert_eq!(played.underruns, 0, "{first}+{second}");
        assert_eq!(
            played.frames(),
            88_200,
            "{first}+{second}: no frames added or lost"
        );
        assert_eq!(
            played.started(),
            vec![(1, 0), (2, 44_100)],
            "{first}+{second}: boundary position"
        );
        // Identical to the uncut signal everywhere after the initial fade-in,
        // including across the track boundary.
        let diff = max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]);
        assert_eq!(
            diff, 0.0,
            "{first}+{second}: output differs from the continuous signal"
        );
    }
}

#[test]
fn gapless_mp3_has_no_added_silence_or_discontinuity() {
    let played = play(&["gap_a.mp3", "gap_b.mp3"], 44_100);
    assert_eq!(played.underruns, 0);
    // Encoder delay and padding are removed: exactly the original number of frames.
    assert_eq!(played.frames(), 88_200);
    assert_eq!(played.started(), vec![(1, 0), (2, 44_100)]);
    let left = played.left();
    let reference = reference_tone(88_200);
    // Around the boundary the lossy signal still follows the continuous tone closely…
    let window = 43_100..45_100;
    let err = max_abs_diff(&left[window.clone()], &reference[window.clone()]);
    assert!(
        err < 0.05,
        "max deviation from the continuous tone near the boundary: {err}"
    );
    // …with no step larger than the tone's own slope allows (AMP·2π·441/44100 ≈ 0.022)…
    let max_step = left[window.clone()]
        .windows(2)
        .fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
    assert!(
        max_step < 0.03,
        "largest sample-to-sample step near the boundary: {max_step}"
    );
    // …and no dip in level (inserted silence would lower the RMS of a short window).
    let boundary_rms = rms(&left[44_000..44_200]);
    assert!(
        (boundary_rms - TONE_RMS).abs() < 0.01,
        "RMS across the boundary: {boundary_rms}"
    );
    println!(
        "REPORT gap_a.mp3+gap_b.mp3: total_frames=88200, max_error_vs_tone={err:.4}, max_step={max_step:.4}, boundary_rms={boundary_rms:.4}"
    );
}

/// Not a guarantee, just a measurement that is recorded in docs/TESTING.md.
/// AAC: the priming in front of every track and the padding at its end are taken out,
/// as the file's edit list says, so that two halves of a continuous tone join the way
/// they were cut.
#[test]
fn gapless_aac_has_no_added_silence_or_discontinuity() {
    let played = play(&["gap_a.aac.m4a", "gap_b.aac.m4a"], 44_100);
    assert_eq!(played.underruns, 0);
    assert_eq!(
        played.frames(),
        88_200,
        "exactly the original number of frames"
    );
    assert_eq!(played.started(), vec![(1, 0), (2, 44_100)]);
    let left = played.left();
    let reference = reference_tone(88_200);
    let window = 43_100..45_100;
    let err = max_abs_diff(&left[window.clone()], &reference[window.clone()]);
    assert!(
        err < 0.05,
        "max deviation from the continuous tone near the boundary: {err}"
    );
    let max_step = left[window.clone()]
        .windows(2)
        .fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
    assert!(
        max_step < 0.03,
        "largest sample-to-sample step near the boundary: {max_step}"
    );
    let boundary_rms = rms(&left[44_000..44_200]);
    assert!(
        (boundary_rms - TONE_RMS).abs() < 0.01,
        "RMS across the boundary: {boundary_rms}"
    );
    // The very start of the first track is the tone, not priming silence.
    let start_err = max_abs_diff(&left[FADE_GUARD..2_000], &reference[FADE_GUARD..2_000]);
    assert!(start_err < 0.05, "deviation at the start: {start_err}");
    println!(
        "REPORT gap_a.aac.m4a+gap_b.aac.m4a: total_frames=88200, max_error_vs_tone={err:.4}, max_step={max_step:.4}, boundary_rms={boundary_rms:.4}"
    );
}

/// Seeking in an AAC file lands where the position says, counted in the music (the
/// priming is not part of the count), and the track's length is the music's.
#[test]
fn aac_positions_are_counted_in_the_music() {
    let mut decoder = TrackDecoder::open(&fixture("gap_a.aac.m4a")).expect("opens");
    assert_eq!(decoder.info().total_frames, Some(44_100));
    assert!(decoder.info().has_gapless_info);
    let (mut whole, mut buf) = (Vec::new(), Vec::new());
    while decoder.next(&mut buf).expect("decodes") {
        whole.extend_from_slice(&buf);
    }
    assert_eq!(whole.len() / 2, 44_100);
    // From the middle: the same samples as in the straight run (after the few
    // packets the decoder needs to settle after a jump).
    for target in [0u64, 1_000, 22_050, 43_000] {
        // A fresh decoder per jump, as playback has (a feed opens its file and seeks).
        let mut decoder = TrackDecoder::open(&fixture("gap_a.aac.m4a")).expect("opens");
        decoder.seek(target).expect("seeks");
        let mut part = Vec::new();
        while decoder.next(&mut buf).expect("decodes") {
            part.extend_from_slice(&buf);
        }
        assert_eq!(part.len() / 2, 44_100 - target as usize, "from {target}");
        let settle = 2 * 2_048.min(part.len() / 2);
        let expected = &whole[target as usize * 2 + settle..];
        let difference = max_abs_diff(&part[settle..], expected);
        assert!(difference < 1e-3, "from {target}: {difference}");
    }
    // Past the end: nothing.
    let mut decoder = TrackDecoder::open(&fixture("gap_a.aac.m4a")).expect("opens");
    decoder.seek(50_000).expect("seeks");
    assert!(!decoder.next(&mut buf).expect("decodes") || buf.is_empty());
}

/// AAC from the two kinds of encoder there are: ffmpeg's (which writes an edit list) and
/// Apple's own (`afconvert`, as Music and iTunes: no edit list, an `iTunSMPB` note). Of
/// a tone of an odd length, exactly the frames that went in come out, in the same place.
#[test]
fn aac_is_trimmed_to_the_music_whoever_encoded_it() {
    const FRAMES: usize = 54_441;
    let tone: Vec<i16> = (0..FRAMES)
        .map(|n| {
            let phase = 2.0 * std::f64::consts::PI * 441.0 * n as f64 / 44_100.0;
            (0.35 * 32_767.0 * phase.sin()) as i16
        })
        .collect();
    let dir = tempfile::tempdir().expect("temp dir");
    let source = dir.path().join("tone.wav");
    write_wav(&source, 44_100, &tone);
    // (file name, program, arguments before the input, arguments after it)
    let encoders: [(&str, &str, &[&str], &[&str]); 2] = [
        (
            "ffmpeg.m4a",
            "ffmpeg",
            &["-v", "error", "-y", "-i"],
            &["-c:a", "aac", "-b:a", "160k"],
        ),
        (
            "apple.m4a",
            "afconvert",
            &["-f", "m4af", "-d", "aac", "-b", "160000"],
            &[],
        ),
    ];
    let mut checked = 0;
    for (name, program, before, after) in encoders {
        let out = dir.path().join(name);
        let made = std::process::Command::new(program)
            .args(before)
            .arg(&source)
            .args(after)
            .arg(&out)
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
        if !made {
            eprintln!("note: {program} is not available; {name} not checked");
            continue;
        }
        let (rate, channels, audio) = decode_file(&out);
        assert_eq!((rate, channels), (44_100, 2), "{name}");
        assert_eq!(audio.len() / 2, FRAMES, "{name}: frames of music");
        // In place: sample for sample against what was encoded (a lossy copy of it).
        let worst = (1_000..FRAMES - 1_000).fold(0f32, |worst, n| {
            worst.max((audio[n * 2] - f32::from(tone[n]) / 32_768.0).abs())
        });
        assert!(worst < 0.02, "{name}: {worst} away from the source");
        let info = TrackDecoder::open(&out).expect("opens").info().clone();
        assert_eq!(info.total_frames, Some(FRAMES as u64), "{name}");
        checked += 1;
    }
    if checked == 0 {
        eprintln!("note: no AAC encoder available; nothing checked");
    }
}

/// An MP4 track counts time in a scale of its own, which need not be its sample rate
/// (most writers take the rate; some take a multiple of it, or milliseconds). The
/// music of an AAC track in another scale is still all of what its edit list names:
/// the track holds it. (Where the scale was not the rate, the length of the music
/// was held against the length of the movie, which is the music's own without the
/// priming in front of it: the priming's length was cut off the end.)
#[test]
fn aac_in_a_track_timed_in_another_scale_than_its_rate_keeps_its_end() {
    let plain = fixture("gap_a.aac.m4a");
    let mut file = std::fs::read(&plain).expect("fixture");
    // The fixture's track with its time scale doubled: the scale, the track's length,
    // the length of every packet and the place the edit begins at are all in ticks
    // half as long. (The length of the edit is in the movie's scale and stays.)
    let moov = file
        .windows(4)
        .rposition(|w| w == b"moov")
        .expect("a moov box");
    let payload = |file: &[u8], kind: &[u8; 4]| {
        moov + 4
            + file[moov..]
                .windows(4)
                .position(|w| w == kind)
                .expect("the box")
    };
    let double = |file: &mut [u8], at: usize| {
        let value: [u8; 4] = file[at..at + 4].try_into().unwrap();
        let doubled = u32::from_be_bytes(value) * 2;
        file[at..at + 4].copy_from_slice(&doubled.to_be_bytes());
    };
    // mdhd: version and flags, two dates, the time scale, the length.
    let mdhd = payload(&file, b"mdhd");
    assert_eq!(file[mdhd], 0, "version 0");
    assert_eq!(file[mdhd + 12..mdhd + 16], 44_100u32.to_be_bytes());
    double(&mut file, mdhd + 12);
    double(&mut file, mdhd + 16);
    // stts: version and flags, the number of entries, then (packets, length of each).
    let stts = payload(&file, b"stts");
    let entries: [u8; 4] = file[stts + 4..stts + 8].try_into().unwrap();
    for entry in 0..u32::from_be_bytes(entries) as usize {
        double(&mut file, stts + 8 + entry * 8 + 4);
    }
    // elst: version and flags, the number of edits, then (length, start, speed).
    let elst = payload(&file, b"elst");
    assert_eq!(file[elst..elst + 8], [0, 0, 0, 0, 0, 0, 0, 1], "one edit");
    double(&mut file, elst + 8 + 4);
    let dir = tempfile::tempdir().expect("temp dir");
    let scaled = dir.path().join("scaled.m4a");
    std::fs::write(&scaled, &file).expect("written");

    let info = TrackDecoder::open(&scaled).expect("opens").info().clone();
    assert_eq!(info.total_frames, Some(44_100));
    assert_eq!(
        info,
        TrackDecoder::open(&plain).expect("opens").info().clone()
    );
    // Sample for sample what the fixture is, to its last frame, and from any place.
    let whole = decode_path(&plain);
    assert_eq!(whole.len(), 44_100 * 2);
    assert!(decode_path(&scaled) == whole);
    for frame in [1_000, 22_050, 43_000] {
        assert!(
            decode_from(&scaled, frame) == decode_from(&plain, frame),
            "from {frame}"
        );
    }

    // An edit that claims more music than the track holds is still held to what the
    // track holds, in either scale: all of it after the priming.
    for (name, mut file) in [
        ("long.m4a", std::fs::read(&plain).expect("fixture")),
        ("long_scaled.m4a", file),
    ] {
        file[elst + 8..elst + 12].copy_from_slice(&60_000u32.to_be_bytes());
        let long = dir.path().join(name);
        std::fs::write(&long, file).expect("written");
        let info = TrackDecoder::open(&long).expect("opens").info().clone();
        assert_eq!(info.total_frames, Some(44_100), "{name}");
        assert!(decode_path(&long) == whole, "{name}");
    }
}

#[test]
fn report_boundary_behaviour_of_other_lossy_formats() {
    for (first, second) in [("gap_a.ogg", "gap_b.ogg"), ("gap_a.mp2", "gap_b.mp2")] {
        let played = play(&[first, second], 44_100);
        assert_eq!(played.underruns, 0);
        assert!(
            played.failures().is_empty(),
            "{first}: {:?}",
            played.failures()
        );
        let frames = played.frames();
        assert!(
            (86_000..=93_000).contains(&frames),
            "{first}: {frames} frames"
        );
        let left = played.left();
        let boundary = played.started().get(1).map_or(0, |s| s.1 as usize);
        let lo = boundary.saturating_sub(1000);
        let hi = (boundary + 1000).min(left.len());
        let max_step = left[lo..hi]
            .windows(2)
            .fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
        let min_rms = left[lo..hi].chunks(100).map(rms).fold(f32::MAX, f32::min);
        println!(
            "REPORT {first}+{second}: total_frames={frames} (source 88200), boundary_at={boundary}, \
             max_step_near_boundary={max_step:.4}, min_100frame_rms_near_boundary={min_rms:.4}"
        );
    }
}

#[test]
fn resampling_keeps_duration_pitch_and_level() {
    for (name, src_rate, out_rate) in [
        ("tone_48k.wav", 48_000u32, 44_100u32),
        ("tone_96k_24bit.flac", 96_000, 44_100),
        ("gap_a.wav", 44_100, 48_000),
    ] {
        let played = play(&[name], out_rate);
        assert_eq!(played.underruns, 0);
        let (_, _, src) = decode_all(name);
        let expected =
            ((src.len() / 2) as u64 * u64::from(out_rate)).div_ceil(u64::from(src_rate)) as usize;
        assert_eq!(played.frames(), expected, "{name}: resampled length");
        let left = played.left();
        let mid = &left[4000..left.len() - 4000];
        let peak = mid.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - AMP).abs() < 0.01, "{name}: peak {peak}");
        let crossings = mid.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32;
        let freq = crossings / (mid.len() as f32 / out_rate as f32);
        let want = if name == "gap_a.wav" { 441.0 } else { 1000.0 };
        assert!((freq - want).abs() < 2.0, "{name}: frequency {freq}");
    }
}

#[test]
fn gapless_also_holds_through_the_resampler() {
    // Two halves of one tone, resampled 44.1 → 48 kHz with one continuous resampler.
    let played = play(&["gap_a.flac", "gap_b.flac"], 48_000);
    assert_eq!(played.frames(), 96_000);
    let left = played.left();
    let boundary = played.started()[1].1 as usize;
    assert!(
        (boundary as i64 - 48_000).abs() <= 1,
        "boundary reported at {boundary}"
    );
    let max_step = left[47_000..49_000]
        .windows(2)
        .fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
    assert!(
        max_step < 0.022,
        "largest step near the boundary: {max_step}"
    );
    // 441 Hz at 48 kHz has a period of 108.84 samples: use a window of ten periods.
    let boundary_rms = rms(&left[47_456..48_544]);
    assert!(
        (boundary_rms - TONE_RMS).abs() < 0.003,
        "RMS across the boundary: {boundary_rms}"
    );
}

#[test]
fn mono_is_played_on_both_channels() {
    let played = play(&["tone_mono.wav"], 44_100);
    assert_eq!(played.frames(), 44_100);
    let frame = &played.pcm[20_000..20_002];
    assert_eq!(frame[0], frame[1]);
    assert!(
        played.left()[1000..]
            .iter()
            .fold(0f32, |m, s| m.max(s.abs()))
            > 0.49,
        "mono source is not attenuated"
    );
}

#[test]
fn seek_starts_at_the_requested_frame() {
    let (_, _, wav) = decode_all("gap_a.wav");
    for name in ["gap_a.wav", "gap_a.flac", "gap_a.alac.m4a", "gap_a.aiff"] {
        let played = play_at(
            &[name],
            44_100,
            500,
            ReplayGainSettings::default(),
            ReplayGainTags::default(),
            1.0,
        );
        assert_eq!(
            played.frames(),
            22_050,
            "{name}: frames after seeking to 500 ms"
        );
        let expected = &wav[22_050 * 2..];
        let diff = max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]);
        assert_eq!(
            diff, 0.0,
            "{name}: audio after seek must match the source exactly"
        );
    }
    // Lossy formats with trimmed encoder delay: same position within codec tolerance.
    let reference = reference_tone(44_100);
    for (name, total) in [
        ("gap_a.mp3", 44_100i64),
        ("gap_a.aac.m4a", 44_100),
        ("gap_a.ogg", 44_160),
    ] {
        let played = play_at(
            &[name],
            44_100,
            500,
            ReplayGainSettings::default(),
            ReplayGainTags::default(),
            1.0,
        );
        let frames = played.frames() as i64;
        assert_eq!(
            frames,
            total - 22_050,
            "{name}: frames after seeking to 500 ms"
        );
        let left = played.left();
        let err = max_abs_diff(
            &left[2000..12_000],
            &reference[22_050 + 2000..22_050 + 12_000],
        );
        println!("REPORT seek {name}: frames={frames}, max_error_vs_tone={err:.4}");
        assert!(
            err < 0.03,
            "{name}: audio after seek is misaligned (error {err})"
        );
    }
}

#[test]
fn seeking_past_the_end_finishes_cleanly() {
    let played = play_at(
        &["gap_a.wav"],
        44_100,
        60_000,
        ReplayGainSettings::default(),
        ReplayGainTags::default(),
        1.0,
    );
    assert_eq!(played.frames(), 0);
    assert!(played.failures().is_empty());
}

/// A place as far on as a number can name lies past the end of every file, whatever
/// it is counted in on the way to its reader: nothing comes from there, and that is
/// no error.
#[test]
fn the_furthest_places_there_are_lie_past_the_end_of_every_file() {
    for name in [
        "gap_a.wav",
        "gap_a.aiff",
        "gap_a.flac",
        "gap_a.alac.m4a",
        "gap_a.aac.m4a",
        "gap_a.mp3",
        "gap_a.mp2",
        "gap_a.ogg",
        "gap_a.opus",
        "gap_a.wv",
        "silence.ape",
    ] {
        for frame in [
            u64::from(u32::MAX) + 7,
            i64::MAX as u64 - 1_000,
            i64::MAX as u64,
            i64::MAX as u64 + 1,
            u64::MAX - 1,
            u64::MAX,
        ] {
            assert_eq!(
                decode_from(&fixture(name), frame),
                Some(Vec::new()),
                "{name} from {frame}"
            );
        }
    }
}

/// Ogg's checksum of a page: a CRC-32 with the polynomial 0x04C11DB7, begun at zero,
/// nothing reflected, over the page with the checksum's own four bytes at zero.
fn ogg_checksum(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for (i, byte) in page.iter().enumerate() {
        let byte = if (22..26).contains(&i) { 0 } else { *byte };
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = match crc & 0x8000_0000 {
                0 => crc << 1,
                _ => (crc << 1) ^ 0x04C1_1DB7,
            };
        }
    }
    crc
}

/// The Ogg file `bytes` with every one of its pages changed by `change` (which is
/// given the page, and whether it is the file's last) and its checksum made anew.
fn ogg_rewritten(bytes: &[u8], mut change: impl FnMut(&mut [u8], bool)) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut at = 0;
    while at + 27 <= out.len() {
        assert_eq!(&out[at..at + 4], b"OggS", "a page at {at}");
        let segments = usize::from(out[at + 26]);
        let body: usize = out[at + 27..at + 27 + segments]
            .iter()
            .map(|n| usize::from(*n))
            .sum();
        let end = at + 27 + segments + body;
        let stored: [u8; 4] = out[at + 22..at + 26].try_into().unwrap();
        assert_eq!(
            ogg_checksum(&out[at..end]).to_le_bytes(),
            stored,
            "page at {at}"
        );
        let last = end == out.len();
        change(&mut out[at..end], last);
        let sum = ogg_checksum(&out[at..end]);
        out[at + 22..at + 26].copy_from_slice(&sum.to_le_bytes());
        at = end;
    }
    assert_eq!(at, out.len(), "the file ends with a page");
    out
}

/// The Ogg file `bytes` as it would be had its stream begun `by` frames later: that
/// much added to the position every page of audio names, and the page's checksum
/// made anew.
fn ogg_begun_later(bytes: &[u8], by: u64) -> Vec<u8> {
    ogg_rewritten(bytes, |page, _| {
        let position: [u8; 8] = page[6..14].try_into().unwrap();
        let position = u64::from_le_bytes(position);
        // (The pages of the headers name position zero; a page on which no packet
        // ends names none, which is written as all ones.)
        if position != 0 && position != u64::MAX {
            page[6..14].copy_from_slice(&(position + by).to_le_bytes());
        }
    })
}

/// The Ogg file `bytes` as a stream of the serial number `serial`: the streams of a
/// chained file each have their own.
fn ogg_with_serial(bytes: &[u8], serial: u32) -> Vec<u8> {
    ogg_rewritten(bytes, |page, _| {
        page[14..18].copy_from_slice(&serial.to_le_bytes());
    })
}

/// The Ogg file `bytes` without the mark on its last page that says the stream ends
/// there: what a recording is that was cut off (and the last stream of every
/// recording of an internet radio). Nothing says how long such a stream is.
fn ogg_cut_off(bytes: &[u8]) -> Vec<u8> {
    ogg_rewritten(bytes, |page, last| {
        if last {
            assert_eq!(page[5] & 0x04, 0x04, "the last page is marked as such");
            page[5] &= !0x04;
        }
    })
}

/// What a file gives from `frame` on, sought on a decoder that was just opened (as
/// playback seeks); `None` if the seek fails.
fn decode_from(path: &std::path::Path, frame: u64) -> Option<Vec<f32>> {
    let mut decoder = TrackDecoder::open(path).expect("opens");
    decoder.seek(frame).ok()?;
    let (mut rest, mut buf) = (Vec::new(), Vec::new());
    while decoder.next(&mut buf).expect("decodes") {
        rest.extend_from_slice(&buf);
    }
    Some(rest)
}

/// An Ogg file need not begin at time zero: one recorded from a stream that was
/// already running, or cut out of a longer one, carries the stream's own time in its
/// pages. Such a file is the same music as one that counts from zero, and it is
/// played, measured and sought in as that one is: its length is its own and not the
/// stream's time at its end, and a place in it is counted from its first frame. (A
/// seek ended the song at once: the place asked for lay before the first time the
/// file knows, which was taken for a place past its end.)
#[test]
fn an_ogg_file_that_begins_later_than_at_zero_is_played_and_sought_in_like_any_other() {
    let dir = tempfile::tempdir().expect("temp dir");
    for name in ["gap_a.ogg", "gap_a.opus"] {
        let plain = fixture(name);
        let late = dir.path().join(format!("late_{name}"));
        let bytes = std::fs::read(&plain).expect("fixture");
        // Ten seconds, and a little that is no whole number of anything.
        std::fs::write(&late, ogg_begun_later(&bytes, 480_000 + 77)).expect("written");

        let whole = decode_path(&plain);
        let info = TrackDecoder::open(&plain).expect("opens").info().clone();
        let channels = info.channels;
        let total = info.total_frames.expect("a length");
        assert_eq!(whole.len() as u64, total * channels as u64, "{name}");

        // From the middle, the place the finding was made at.
        let rest = decode_from(&late, 22_050).expect("seeks");
        assert_eq!(
            rest.len() as u64,
            (total - 22_050) * channels as u64,
            "{name}: frames from the middle on"
        );
        // Its length and all else that is said of it.
        let late_info = TrackDecoder::open(&late).expect("opens").info().clone();
        assert_eq!(late_info, info, "{name}");
        // Played through: sample for sample the other file.
        assert_eq!(decode_path(&late), whole, "{name}: played through");
        // From any place: what the other file gives from there, and nothing past
        // the end.
        for frame in [
            1,
            100,
            5_000,
            22_050,
            40_000,
            total - 1,
            total,
            total + 9_000,
        ] {
            let rest = decode_from(&late, frame).expect("seeks");
            assert_eq!(
                Some(&rest),
                decode_from(&plain, frame).as_ref(),
                "{name} from {frame}"
            );
            let left = total.saturating_sub(frame) * channels as u64;
            assert_eq!(rest.len() as u64, left, "{name} from {frame}");
        }
        // Its sound is told as the same sound (the print is of the packets).
        assert_eq!(
            oneum::audio::decoder::sound_print(&late),
            oneum::audio::decoder::sound_print(&plain),
            "{name}"
        );
        assert!(oneum::audio::decoder::sound_print(&late).is_some());
        // And through the feed, from the beginning and from half a second in.
        for start_ms in [0, 500] {
            let played = play_file_at(&late, info.sample_rate, start_ms);
            let expected = play_file_at(&plain, info.sample_rate, start_ms);
            assert!(played.failures().is_empty(), "{name}");
            assert_eq!(played.underruns, 0);
            let frames = total - start_ms * u64::from(info.sample_rate) / 1_000;
            assert_eq!(played.frames() as u64, frames, "{name} from {start_ms} ms");
            assert_eq!(played.pcm, expected.pcm, "{name} from {start_ms} ms");
        }
    }
}

/// A Matroska file made by ffmpeg from the WAV fixture, its audio kept as it is (so
/// that what it holds is known); `None` where there is no ffmpeg.
fn matroska_of_the_fixture(path: &std::path::Path) -> Option<Vec<u8>> {
    if !have_ffmpeg() {
        return None;
    }
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(fixture("gap_a.wav"))
        .args(["-c:a", "pcm_s16le"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg could not write {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    Some(std::fs::read(path).expect("written"))
}

/// A Matroska file whose index begins later than its sound (as that of a film does,
/// which names the key frames of the pictures: the first of them need not be where
/// the sound begins) is sought in from its first frame all the same. Its reader
/// knows no way to a place before the first entry of the index; there is none but
/// from the beginning of the file, which is where a decoder that was just opened
/// still is. (Such a seek ended the song at once, like one past the end.)
#[test]
fn a_matroska_file_is_sought_in_before_the_first_entry_of_its_index() {
    let dir = tempfile::tempdir().expect("temp dir");
    let plain = dir.path().join("plain.mka");
    let Some(bytes) = matroska_of_the_fixture(&plain) else {
        eprintln!("note: skipped, ffmpeg is not installed");
        return;
    };
    let whole = decode_path(&plain);
    assert_eq!(whole.len(), 44_100 * 2);
    // An index whose first entry is 40 ms in (it was at the beginning: the entry's
    // time is the element B3 of one byte, the first after the index's own name).
    let cues = bytes
        .windows(4)
        .rposition(|w| w == [0x1C, 0x53, 0xBB, 0x6B])
        .expect("an index");
    let time = cues
        + bytes[cues..]
            .windows(3)
            .position(|w| w == [0xB3, 0x81, 0x00])
            .expect("a first entry at time zero");
    let mut indexed_later = bytes.clone();
    indexed_later[time + 2] = 40;
    let later = dir.path().join("indexed_later.mka");
    std::fs::write(&later, indexed_later).expect("written");

    assert_eq!(
        TrackDecoder::open(&later).expect("opens").info().clone(),
        TrackDecoder::open(&plain).expect("opens").info().clone()
    );
    assert!(decode_path(&later) == whole);
    // Places before the entry (in the file's first packet, whose time is exact): the
    // very frames. The place asked of the reader is an eighth of a second before
    // the one sought, so "before the entry" reaches to 165 ms.
    for frame in [1usize, 441, 1_763, 1_764, 3_000, 4_000] {
        let rest = decode_from(&later, frame as u64).expect("seeks");
        assert!(rest == whole[frame * 2..], "from {frame}");
    }
    // Any other place, and one past the end: what the file with its index at the
    // beginning gives. (A place further in is found to the millisecond, which is
    // what this container counts time in.)
    for frame in [7_000, 7_500, 22_050, 40_000, 44_099, 44_100, 50_000] {
        let rest = decode_from(&later, frame).expect("seeks");
        assert!(Some(rest) == decode_from(&plain, frame), "from {frame}");
    }
    // Through the feed, from 10 ms in.
    let played = play_file_at(&later, 44_100, 10);
    assert!(played.failures().is_empty());
    assert_eq!(played.underruns, 0);
    assert_eq!(played.frames(), 44_100 - 441);
    let expected = &whole[441 * 2..];
    let difference = max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]);
    assert_eq!(difference, 0.0);
}

/// A Matroska file of `seconds` of two tones that slide upwards (so that no stretch
/// of it is like another), at `rate`, kept without loss (FLAC), made by ffmpeg with
/// `more` said before the output. To the file `path`; or, where `piped`, through a
/// pipe, which leaves the file without an index and without a length, as a recording
/// that was never finished is.
fn matroska_of_tones(path: &std::path::Path, rate: u32, seconds: u32, more: &[&str], piped: bool) {
    let tones = format!(
        "aevalsrc=0.4*sin(2*PI*(200+40*t)*t)|0.4*sin(2*PI*(300+30*t)*t):s={rate}:d={seconds}"
    );
    let mut ffmpeg = std::process::Command::new("ffmpeg");
    ffmpeg
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", &tones])
        .args(["-c:a", "flac", "-sample_fmt", "s16"])
        .args(more)
        .stdin(std::process::Stdio::null());
    let output = if piped {
        ffmpeg.args(["-f", "matroska", "pipe:1"]).output()
    } else {
        ffmpeg.arg(path).output()
    }
    .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg could not write {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    if piped {
        std::fs::write(path, output.stdout).expect("written");
    }
}

/// A place anywhere in a Matroska file is found: what comes from it is what comes
/// there when the file is played through, also where the place lies in a later one
/// of the file's clusters (the stretches of some seconds its sound is kept in, each
/// with an entry in the file's index), and in the last one.
///
/// (The reader of these files, told to go to a place past the first cluster, stops
/// at the beginning of the cluster after the one the place is in, and says so; for a
/// place in the last cluster it finds nothing at all. What it said was not looked
/// at: the song went on up to five seconds after the place sought, and ended at
/// once for a place in its last seconds.)
#[test]
fn a_place_in_any_cluster_of_a_matroska_file_is_found() {
    if !have_ffmpeg() {
        eprintln!("note: skipped, ffmpeg is not installed");
        return;
    }
    const RATE: u32 = 48_000;
    const SECONDS: u32 = 23;
    const TOTAL: usize = (RATE * SECONDS) as usize;
    let dir = tempfile::tempdir().expect("temp dir");
    // At 48 kHz with packets of 4,800 frames every packet begins at a whole number
    // of milliseconds, which is what this container writes times in: every place is
    // known to the frame.
    let exact = dir.path().join("clusters.mka");
    matroska_of_tones(&exact, RATE, SECONDS, &["-frame_size", "4800"], false);
    let bytes = std::fs::read(&exact).expect("written");
    let clusters = bytes
        .windows(4)
        .filter(|w| *w == [0x1F, 0x43, 0xB6, 0x75])
        .count();
    assert!(clusters >= 4, "{clusters} clusters");
    let whole = decode_path(&exact);
    assert_eq!(whole.len(), TOTAL * 2);
    let info = TrackDecoder::open(&exact).expect("opens").info().clone();
    assert_eq!(info.total_frames, Some(TOTAL as u64));

    // A place in every second (so in every cluster, early and late in it), the
    // first frames and the last ones, and around where a cluster ends.
    let mut places: Vec<usize> = (0..SECONDS as usize)
        .map(|second| second * RATE as usize + 1_234)
        .collect();
    places.extend([0, 1, 4_799, 4_800, TOTAL - 4_801, TOTAL - 4_800, TOTAL - 1]);
    for cluster in 1..clusters {
        let about = cluster * 5 * RATE as usize;
        places.extend([about - 9_600, about - 1, about, about + 1, about + 9_600]);
    }
    places.retain(|frame| *frame < TOTAL);
    for &frame in &places {
        let rest = decode_from(&exact, frame as u64).expect("seeks");
        assert_eq!(rest.len() / 2, TOTAL - frame, "frames from {frame} on");
        assert!(rest == whole[frame * 2..], "from {frame}");
    }
    // Past the end: nothing.
    for frame in [TOTAL, TOTAL + 5, TOTAL * 2] {
        assert_eq!(decode_from(&exact, frame as u64), Some(Vec::new()));
    }
    // Through the feed: the position the player is told is where the sound is.
    for start_ms in [4_900u64, 7_000, 12_500, 20_100, 22_950] {
        let played = play_file_at(&exact, RATE, start_ms);
        assert!(played.failures().is_empty(), "from {start_ms} ms");
        assert_eq!(played.underruns, 0);
        let start = (start_ms * u64::from(RATE) / 1_000) as usize;
        assert_eq!(played.frames(), TOTAL - start, "from {start_ms} ms");
        let expected = &whole[start * 2..];
        let difference = max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]);
        assert_eq!(difference, 0.0, "from {start_ms} ms");
    }

    // The same file as it comes out of a pipe: no index and no length, and every
    // place is come to by reading on from the beginning.
    let unfinished = dir.path().join("unfinished.mka");
    matroska_of_tones(&unfinished, RATE, SECONDS, &["-frame_size", "4800"], true);
    assert!(decode_path(&unfinished) == whole);
    for &frame in &places {
        let rest = decode_from(&unfinished, frame as u64).expect("seeks");
        assert!(rest == whole[frame * 2..], "without an index, from {frame}");
    }

    // An index that is out of order (the entries for five and for ten seconds, each
    // the element B3 with two bytes of milliseconds, with their times changed over)
    // sends the reader to the wrong cluster for some places: every place is still
    // come to, from an entry before it.
    let cues = bytes
        .windows(4)
        .rposition(|w| w == [0x1C, 0x53, 0xBB, 0x6B])
        .expect("an index");
    let entry = |millis: u16| {
        let [high, low] = millis.to_be_bytes();
        cues + 2
            + bytes[cues..]
                .windows(4)
                .position(|w| w == [0xB3, 0x82, high, low])
                .expect("an entry at that time")
    };
    let (five, ten) = (entry(5_000), entry(10_000));
    let mut disordered = bytes.clone();
    disordered[five..five + 2].copy_from_slice(&10_000u16.to_be_bytes());
    disordered[ten..ten + 2].copy_from_slice(&5_000u16.to_be_bytes());
    let out_of_order = dir.path().join("out_of_order.mka");
    std::fs::write(&out_of_order, disordered).expect("written");
    for &frame in &places {
        let rest = decode_from(&out_of_order, frame as u64).expect("seeks");
        assert!(
            rest == whole[frame * 2..],
            "index out of order, from {frame}"
        );
    }

    // At 44.1 kHz a millisecond is 44.1 frames, and a packet's time says where it
    // begins to the millisecond only: a place is found to within one, also in the
    // last frames of the file.
    const CD: usize = 44_100;
    const CD_TOTAL: usize = CD * SECONDS as usize;
    let rounded = dir.path().join("rounded.mka");
    matroska_of_tones(&rounded, CD as u32, SECONDS, &[], false);
    let whole = decode_path(&rounded);
    assert_eq!(whole.len(), CD_TOTAL * 2);
    let mut places: Vec<usize> = (0..SECONDS as usize)
        .map(|second| second * CD + 1_234)
        .collect();
    places.extend([CD_TOTAL - 4_000, CD_TOTAL - 100]);
    for frame in places {
        let rest = decode_from(&rounded, frame as u64).expect("seeks");
        let found = (frame - 45..=frame + 45).find(|at| rest == whole[at * 2..]);
        assert!(found.is_some(), "from {frame}: {} frames", rest.len() / 2);
    }
}

/// A chained Ogg file (one stream after another in one file: what a recording of an
/// internet radio is, where every song is a stream of its own) is played through
/// all of its streams, each as the file it would be alone, one right after the
/// other. (It ended with the first.) A stream of another sample rate or number of
/// channels ends the song where it begins: one song is played at one rate.
#[test]
fn a_chained_ogg_file_is_played_through_every_one_of_its_streams() {
    let dir = tempfile::tempdir().expect("temp dir");
    let read = |name: &str| std::fs::read(fixture(name)).expect("fixture");
    for (a, b) in [("gap_a.ogg", "gap_b.ogg"), ("gap_a.opus", "gap_b.opus")] {
        let (first, second) = (decode_path(&fixture(a)), decode_path(&fixture(b)));
        let chained = dir.path().join(format!("chained_{a}"));
        std::fs::write(&chained, [read(a), read(b), read(a)].concat()).expect("written");
        let whole = decode_path(&chained);
        assert_eq!(whole.len(), 2 * first.len() + second.len(), "{a}");
        let (one, rest) = whole.split_at(first.len());
        let (two, three) = rest.split_at(second.len());
        assert!(one == first && two == second && three == first, "{a}");
        // A place in the first stream is found as in the file that stream is, and
        // the others follow it.
        let from = decode_from(&chained, 22_050).expect("seeks");
        let alone = decode_from(&fixture(a), 22_050).expect("seeks");
        assert_eq!(from.len(), alone.len() + second.len() + first.len(), "{a}");
        assert!(from[..alone.len()] == alone && from[alone.len()..] == whole[first.len()..]);
        // A place in the second stream: found as in the file that stream is, and the
        // third follows. (The song ended there: the place lies past the end of the
        // first stream, which was all a decoder that had just been opened knew.)
        let channels = TrackDecoder::open(&chained).expect("opens").info().channels;
        let (before, into) = ((first.len() / channels) as u64, 20_000);
        let from = decode_from(&chained, before + into).expect("seeks");
        let alone = decode_from(&fixture(b), into).expect("seeks");
        assert_eq!(from.len(), alone.len() + first.len(), "{a}: in the second");
        assert!(from[..alone.len()] == alone && from[alone.len()..] == first);
        // Through the feed: every frame, in one piece.
        let info = TrackDecoder::open(&chained).expect("opens").info().clone();
        let played = play_file(&chained, info.sample_rate);
        assert!(played.failures().is_empty(), "{a}");
        assert_eq!(played.underruns, 0, "{a}");
        assert_eq!(played.frames() * info.channels, whole.len(), "{a}");
        // And from a second and a half in, which is in the second stream: as the
        // player goes on after a pause, a change of the output, a restored session.
        let played = play_file_at(&chained, info.sample_rate, 1_500);
        assert!(played.failures().is_empty(), "{a}");
        let start = 1_500 * info.sample_rate as usize / 1_000;
        assert_eq!(played.frames(), whole.len() / 2 - start, "{a} from 1.5 s");
        // And a stream that began later than at zero is one like any other.
        let late = dir.path().join(format!("chained_late_{a}"));
        let later = ogg_begun_later(&read(b), 96_000);
        std::fs::write(&late, [read(a), later, read(a)].concat()).expect("written");
        assert!(decode_path(&late) == whole, "{a}");
    }
    // Vorbis at 44.1 kHz, then Opus at 48 kHz: the song is the first of them.
    let mixed = dir.path().join("mixed.ogg");
    std::fs::write(&mixed, [read("gap_a.ogg"), read("gap_a.opus")].concat()).expect("written");
    assert!(decode_path(&mixed) == decode_path(&fixture("gap_a.ogg")));
}

/// What a chained Ogg file made of the files `links` (each a stream of the chain,
/// written to `dir` as a file of its own too) must give: all of it, its length in
/// frames, and what comes from the frame `frame` on. That is the stream the frame
/// lies in from there, as the file that stream is gives it alone, and the streams
/// after it whole.
struct Chain {
    path: PathBuf,
    alone: Vec<PathBuf>,
    /// The frames of each stream, decoded alone.
    lengths: Vec<u64>,
    channels: usize,
    rate: u32,
}

impl Chain {
    fn write(dir: &std::path::Path, name: &str, links: &[Vec<u8>]) -> Chain {
        let path = dir.join(format!("{name}.ogg"));
        std::fs::write(&path, links.concat()).expect("written");
        let alone: Vec<PathBuf> = (0..links.len())
            .map(|k| dir.join(format!("{name}_stream_{k}.ogg")))
            .collect();
        for (file, link) in alone.iter().zip(links) {
            std::fs::write(file, link).expect("written");
        }
        let info = TrackDecoder::open(&alone[0]).expect("opens").info().clone();
        let lengths = alone
            .iter()
            .map(|file| (decode_path(file).len() / info.channels) as u64)
            .collect();
        Chain {
            path,
            alone,
            lengths,
            channels: info.channels,
            rate: info.sample_rate,
        }
    }

    fn total(&self) -> u64 {
        self.lengths.iter().sum()
    }

    /// Where stream `k` begins in the chain, in frames.
    fn begins(&self, k: usize) -> u64 {
        self.lengths[..k].iter().sum()
    }

    fn from(&self, frame: u64) -> Vec<f32> {
        let mut expected = Vec::new();
        let mut begins = 0;
        for (file, length) in self.alone.iter().zip(&self.lengths) {
            if frame >= begins + length {
                // (All of this stream lies before the place.)
            } else if frame > begins {
                expected.extend(decode_from(file, frame - begins).expect("seeks"));
            } else {
                expected.extend(decode_path(file));
            }
            begins += length;
        }
        expected
    }

    /// Places in every stream: its first frames, its middle, its last frames; and
    /// the end of the file and places past it.
    fn places(&self) -> Vec<u64> {
        let mut places = Vec::new();
        for (k, length) in self.lengths.iter().enumerate() {
            let begins = self.begins(k);
            let within = [0, 1, 700, length / 2, length - 3_000, length - 1];
            places.extend(within.map(|into| begins + into));
        }
        places.extend([self.total(), self.total() + 1, self.total() + 50_000]);
        places
    }

    /// The chain is its streams one after the other, as long as all of them, and
    /// every place in it is found: by a decoder that was just opened, and through
    /// the feed (from `starts_ms`).
    fn check(&self, what: &str, starts_ms: &[u64]) {
        let whole = decode_path(&self.path);
        assert!(whole == self.from(0), "{what}: played through");
        let info = TrackDecoder::open(&self.path)
            .expect("opens")
            .info()
            .clone();
        assert_eq!(info.total_frames, Some(self.total()), "{what}: its length");
        for frame in self.places() {
            let rest = decode_from(&self.path, frame).expect("seeks");
            let expected = self.from(frame);
            assert_eq!(
                rest.len() / self.channels,
                expected.len() / self.channels,
                "{what}: frames from {frame} on"
            );
            assert!(rest == expected, "{what}: from {frame}");
        }
        // Read from memory (memory playback) it is the same file.
        let in_memory = || {
            let file = oneum::audio::source::FileInMemory::start(&self.path)
                .expect("opens")
                .expect("fits in memory");
            TrackDecoder::open_in_memory(file).expect("opens")
        };
        assert_eq!(
            in_memory().info().total_frames,
            Some(self.total()),
            "{what}"
        );
        let last = self.begins(self.lengths.len() - 1) + 1_234;
        let mut decoder = in_memory();
        decoder.seek(last).expect("seeks");
        let (mut rest, mut block) = (Vec::new(), Vec::new());
        while decoder.next(&mut block).expect("decodes") {
            rest.extend_from_slice(&block);
        }
        assert!(rest == self.from(last), "{what}: from memory, from {last}");
        for &start_ms in starts_ms {
            let played = play_file_at(&self.path, self.rate, start_ms);
            assert!(played.failures().is_empty(), "{what} from {start_ms} ms");
            assert_eq!(played.underruns, 0, "{what} from {start_ms} ms");
            let start = start_ms * u64::from(self.rate) / 1_000;
            let expected = self.from(start);
            assert_eq!(
                played.frames() as u64,
                self.total() - start,
                "{what} from {start_ms} ms"
            );
            let guard = FADE_GUARD * 2;
            assert!(
                played.pcm[guard..] == expected[guard..],
                "{what} from {start_ms} ms"
            );
        }
    }
}

/// A chained Ogg file is one song: as long as all of its streams together, and a
/// place in any of them is found, by a decoder that has just been opened (which is
/// how the player goes to a place: it begins the song anew there after a seek, a
/// long pause, a change of the output, another speed, a restored session). What
/// comes from a place is what comes there when the file is played through.
///
/// (A decoder that was just opened knew the first stream alone: its length was said
/// to be the file's, and a place past it ended the song.)
#[test]
fn a_place_in_any_stream_of_a_chained_ogg_file_is_found() {
    let dir = tempfile::tempdir().expect("temp dir");
    let read = |name: &str| std::fs::read(fixture(name)).expect("fixture");
    for (a, b) in [("gap_a.ogg", "gap_b.ogg"), ("gap_a.opus", "gap_b.opus")] {
        // Three streams, each with a serial number of its own, as a recording has
        // them; the third begins later than at zero (it goes on counting from where
        // the radio was).
        let third = ogg_begun_later(&ogg_with_serial(&read(a), 0x0A0B_0C0D), 96_000 + 5);
        let chain = Chain::write(
            dir.path(),
            &format!("three_{a}"),
            &[read(a), read(b), third],
        );
        assert_eq!(chain.lengths.len(), 3);
        chain.check(a, &[0, 400, 1_500, 2_600]);
        // The same sound is told of it as of its first stream (see `sound_print`).
        assert_eq!(
            oneum::audio::decoder::sound_print(&chain.path),
            oneum::audio::decoder::sound_print(&fixture(a)),
        );
    }
}

/// The last stream of a recording that was cut off has no last page, and nothing
/// says how long it is; a stream in the middle of a file may lack it as well (a
/// radio that began anew without ending what it sent). Such a file is measured and
/// gone to places in all the same: a stream that does not say where it ends is read
/// through to find out, without being decoded.
#[test]
fn streams_that_do_not_say_where_they_end_are_passed_over_all_the_same() {
    let dir = tempfile::tempdir().expect("temp dir");
    let read = |name: &str| std::fs::read(fixture(name)).expect("fixture");
    for (a, b) in [("gap_a.ogg", "gap_b.ogg"), ("gap_a.opus", "gap_b.opus")] {
        let (first, second) = (read(a), read(b));
        let third = ogg_with_serial(&read(a), 0x0A0B_0C0D);
        // The last stream cut off: what a recording of a radio is.
        let links = [first.clone(), second.clone(), ogg_cut_off(&third)];
        Chain::write(dir.path(), &format!("cut_{a}"), &links).check(a, &[1_500, 2_600]);
        // The first without its last page, and one after it.
        let links = [ogg_cut_off(&first), second.clone()];
        Chain::write(dir.path(), &format!("first_{a}"), &links).check(a, &[1_500]);
        // None of them says where it ends.
        let links = [
            ogg_cut_off(&first),
            ogg_cut_off(&second),
            ogg_cut_off(&third),
        ];
        Chain::write(dir.path(), &format!("none_{a}"), &links).check(a, &[2_600]);
    }
}

/// A recording of some hours is some dozens of streams and megabytes: every one of
/// them is counted and found, also where the file is too large for its reader to
/// look through it page by page (it then looks for places by halving).
#[test]
fn a_chained_ogg_file_of_many_streams_is_measured_and_gone_to_places_in() {
    let dir = tempfile::tempdir().expect("temp dir");
    let read = |name: &str| std::fs::read(fixture(name)).expect("fixture");
    for (a, b) in [("gap_a.ogg", "gap_b.ogg"), ("gap_a.opus", "gap_b.opus")] {
        let links: Vec<Vec<u8>> = (0..48u32)
            .map(|k| ogg_with_serial(&read(if k % 2 == 0 { a } else { b }), 0x5000 + k))
            .collect();
        let chain = Chain::write(dir.path(), &format!("many_{a}"), &links);
        assert!(std::fs::metadata(&chain.path).expect("written").len() > 300_000);
        let info = TrackDecoder::open(&chain.path)
            .expect("opens")
            .info()
            .clone();
        assert_eq!(info.total_frames, Some(chain.total()), "{a}");
        assert!(decode_path(&chain.path) == chain.from(0), "{a}");
        for k in [0, 1, 2, 23, 46, 47] {
            for into in [0, 1, 10_000, chain.lengths[k] - 1] {
                let frame = chain.begins(k) + into;
                let rest = decode_from(&chain.path, frame).expect("seeks");
                assert!(rest == chain.from(frame), "{a}: stream {k}, frame {into}");
            }
        }
        let past = chain.total() + 7;
        assert_eq!(decode_from(&chain.path, past), Some(Vec::new()), "{a}");
    }
}

/// The Matroska fixture as bytes: `tests/fixtures/clusters_48k.mka`, four seconds of
/// a tone that slides upwards (the right channel is the left turned over), at 48 kHz,
/// kept without loss (FLAC) in packets of 4,800 frames (so that every packet begins
/// at a whole number of milliseconds, which is what this container writes times in),
/// in four clusters of a second each, with an index that names every one of them.
fn matroska_fixture() -> Vec<u8> {
    std::fs::read(fixture("clusters_48k.mka")).expect("fixture")
}

/// `bytes` with the element named `id` made into one that says nothing (a "Void" of
/// the same length): a Matroska file without that element. For elements whose
/// length is written in one byte. (The element is where its name stands last in the
/// file for the index, which is at the end and is named in the table of contents at
/// the beginning as well; where it stands first for the others, which are in the
/// file's head.)
fn matroska_without(bytes: &[u8], id: &[u8]) -> Vec<u8> {
    let mut places = bytes.windows(id.len());
    let at = if id == MATROSKA_INDEX {
        places.rposition(|window| window == id)
    } else {
        places.position(|window| window == id)
    }
    .expect("the element");
    let mut out = bytes.to_vec();
    let length = usize::from(out[at + id.len()] & 0x7F);
    assert_eq!(out[at + id.len()] & 0x80, 0x80, "a length of one byte");
    let whole = id.len() + 1 + length;
    assert!((2..=0x80).contains(&whole));
    // The name of a Void, the length of what is left as one byte, and zeros.
    out[at] = 0xEC;
    out[at + 1] = 0x80 | (whole - 2) as u8;
    out[at + 2..at + whole].fill(0);
    out
}

const MATROSKA_INDEX: [u8; 4] = [0x1C, 0x53, 0xBB, 0x6B];
const MATROSKA_LENGTH: [u8; 2] = [0x44, 0x89];
const MATROSKA_PACKET_LENGTH: [u8; 3] = [0x23, 0xE3, 0x83];

/// A place anywhere in a Matroska file is found: what comes from it is what comes
/// there when the file is played through, in every one of the file's clusters (the
/// stretches its sound is kept in, each with an entry in the file's index), early
/// and late in it and where one ends and the next begins. With the file in the
/// fixtures, so that this is looked at wherever the tests run.
///
/// The same in files that lack what the reader would go by: one without a length
/// (the reader stops late in it all the same, and is asked for earlier places all
/// the same), one without an index, and one without an index whose packets do not
/// say how long they are (the reader finds a place in it by reading on and stops
/// one packet after the time it is asked for, which is still before the place:
/// it is left there, and not asked for anything it cannot do).
#[test]
fn a_place_anywhere_in_the_matroska_fixture_is_found() {
    const RATE: usize = 48_000;
    const TOTAL: usize = 4 * RATE;
    let dir = tempfile::tempdir().expect("temp dir");
    let bytes = matroska_fixture();
    let clusters = bytes
        .windows(4)
        .filter(|w| *w == [0x1F, 0x43, 0xB6, 0x75])
        .count();
    assert_eq!(clusters, 4);
    let whole = decode_path(&fixture("clusters_48k.mka"));
    assert_eq!(whole.len(), TOTAL * 2);
    // (No stretch of it is like another: a place is told by what comes from it.)
    assert!(whole[..RATE] != whole[RATE..2 * RATE]);
    let info = TrackDecoder::open(&fixture("clusters_48k.mka"))
        .expect("opens")
        .info()
        .clone();
    assert_eq!(info.total_frames, Some(TOTAL as u64));
    assert_eq!((info.sample_rate, info.channels), (RATE as u32, 2));

    // A place in every quarter of a second, the first frames and the last ones, and
    // around where a cluster ends.
    let mut places: Vec<usize> = (0..16).map(|quarter| quarter * RATE / 4 + 1_234).collect();
    places.extend([0, 1, 4_799, 4_800, TOTAL - 4_801, TOTAL - 4_800, TOTAL - 1]);
    for cluster in 1..clusters {
        let about = cluster * RATE;
        places.extend([about - 9_600, about - 1, about, about + 1, about + 9_600]);
    }
    let without_index = matroska_without(&bytes, &MATROSKA_INDEX);
    let files = [
        ("the fixture", bytes.clone(), Some(TOTAL as u64)),
        (
            "without a length",
            matroska_without(&bytes, &MATROSKA_LENGTH),
            None,
        ),
        (
            "without an index",
            without_index.clone(),
            Some(TOTAL as u64),
        ),
        (
            "without an index or lengths of packets",
            matroska_without(&without_index, &MATROSKA_PACKET_LENGTH),
            Some(TOTAL as u64),
        ),
    ];
    for (what, file, length) in files {
        let path = dir.path().join("file.mka");
        std::fs::write(&path, file).expect("written");
        let info = TrackDecoder::open(&path).expect("opens").info().clone();
        assert_eq!(info.total_frames, length, "{what}");
        assert!(decode_path(&path) == whole, "{what}: played through");
        for &frame in &places {
            let rest = decode_from(&path, frame as u64).expect("seeks");
            assert_eq!(
                rest.len() / 2,
                TOTAL - frame,
                "{what}: frames from {frame} on"
            );
            assert!(rest == whole[frame * 2..], "{what}: from {frame}");
        }
        // Past the end: nothing.
        for frame in [TOTAL, TOTAL + 5, TOTAL * 2] {
            let rest = decode_from(&path, frame as u64);
            assert_eq!(rest, Some(Vec::new()), "{what}");
        }
        // Through the feed: the position the player is told is where the sound is.
        for start_ms in [900u64, 1_500, 2_050, 3_950] {
            let played = play_file_at(&path, RATE as u32, start_ms);
            assert!(played.failures().is_empty(), "{what} from {start_ms} ms");
            assert_eq!(played.underruns, 0);
            let start = start_ms as usize * RATE / 1_000;
            assert_eq!(played.frames(), TOTAL - start, "{what} from {start_ms} ms");
            let guard = FADE_GUARD * 2;
            assert!(
                played.pcm[guard..] == whole[start * 2..][guard..],
                "{what} from {start_ms} ms"
            );
        }
    }
}

#[test]
fn replaygain_and_volume_scale_the_output() {
    let tags = ReplayGainTags {
        track_gain_db: Some(-6.0206),
        track_peak: Some(AMP),
        ..Default::default()
    };
    let rg = ReplayGainSettings {
        mode: ReplayGainMode::Track,
        preamp_db: 0.0,
        prevent_clipping: true,
    };
    let played = play_at(&["gap_a.wav"], 44_100, 0, rg, tags, 1.0);
    let peak = played.left()[1000..]
        .iter()
        .fold(0f32, |m, s| m.max(s.abs()));
    assert!(
        (peak - AMP * 0.5).abs() < 0.001,
        "ReplayGain -6 dB: peak {peak}"
    );

    let off = play_at(
        &["gap_a.wav"],
        44_100,
        0,
        ReplayGainSettings::default(),
        tags,
        1.0,
    );
    let peak = off.left()[1000..].iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!((peak - AMP).abs() < 0.001, "ReplayGain off: peak {peak}");

    // Volume 0.5 on the cubic curve is a gain of 0.125.
    let quiet = play_at(
        &["gap_a.wav"],
        44_100,
        0,
        ReplayGainSettings::default(),
        ReplayGainTags::default(),
        0.5,
    );
    let peak = quiet.left()[1000..]
        .iter()
        .fold(0f32, |m, s| m.max(s.abs()));
    assert!((peak - AMP * 0.125).abs() < 0.001, "volume: peak {peak}");
}

#[test]
fn replaygain_never_clips_with_prevention() {
    let tags = ReplayGainTags {
        track_gain_db: Some(12.0),
        track_peak: Some(AMP),
        ..Default::default()
    };
    let rg = ReplayGainSettings {
        mode: ReplayGainMode::Track,
        preamp_db: 6.0,
        prevent_clipping: true,
    };
    let played = play_at(&["gap_a.wav"], 44_100, 0, rg, tags, 1.0);
    let peak = played.pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(
        peak <= 1.0 && peak > 0.99,
        "gain is capped at 1/peak: {peak}"
    );
}

#[test]
fn broken_files_fail_without_stopping_the_engine() {
    let missing = play(&["does_not_exist.flac"], 44_100);
    assert_eq!(
        missing.failures(),
        vec![(1, PlaybackErrorKind::FileMissing)]
    );
    assert_eq!(missing.frames(), 0);

    for name in ["garbage.mp3", "empty.flac"] {
        let played = play(&[name], 44_100);
        let failures = played.failures();
        assert_eq!(failures.len(), 1, "{name}: {failures:?}");
        assert!(
            matches!(
                failures[0].1,
                PlaybackErrorKind::Unsupported | PlaybackErrorKind::Corrupt
            ),
            "{name}: {failures:?}"
        );
    }

    // A truncated file plays what is there and ends.
    let truncated = play(&["truncated.mp3"], 44_100);
    assert!(
        truncated.frames() > 5_000 && truncated.frames() < 44_100,
        "{}",
        truncated.frames()
    );

    // Damage in the middle of a file is skipped and the next track still plays gaplessly after it.
    let damaged = play(&["damaged_middle.flac", "gap_b.wav"], 44_100);
    let started = damaged.started();
    assert_eq!(
        started.len(),
        2,
        "next track must start: {:?}",
        damaged.events
    );
    assert!(damaged.frames() > 44_100, "{}", damaged.frames());
    let (_, _, b) = decode_all("gap_b.wav");
    let tail = &damaged.pcm[damaged.pcm.len() - 20_000..];
    assert_eq!(max_abs_diff(tail, &b[b.len() - 20_000..]), 0.0);
}

#[test]
fn rapid_restarts_never_mix_in_stale_audio() {
    let (mut engine, mut renderer) =
        Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    let slot = NextSlot::new();
    slot.set(NextTrack::End);
    let mut last_epoch = 0;
    // A burst of seeks/track changes; only the last one may ever be heard.
    for i in 0..25u64 {
        let name = if i % 2 == 0 {
            "tone_mono.wav"
        } else {
            "gap_a.wav"
        };
        last_epoch = engine
            .start_feed(request(100 + i, name), i * 10, slot.clone())
            .expect("feed");
        if i % 5 == 0 {
            std::thread::sleep(Duration::from_millis(3));
            engine.poll(&mut Vec::new());
        }
    }
    last_epoch = {
        let e = engine
            .start_feed(request(999, "gap_a.wav"), 250, slot.clone())
            .expect("feed");
        assert!(e > last_epoch);
        e
    };
    engine.set_playing(true);
    let queue = [request(999, "gap_a.wav")];
    let played = pump(&mut engine, &mut renderer, &queue, &slot);
    for e in &played.events {
        let epoch = match e {
            EngineEvent::TrackStarted { epoch, .. }
            | EngineEvent::TrackFailed { epoch, .. }
            | EngineEvent::FeedFinished { epoch, .. }
            | EngineEvent::Drained { epoch } => *epoch,
            _ => last_epoch,
        };
        assert_eq!(
            epoch, last_epoch,
            "event from a stale feed leaked through: {e:?}"
        );
    }
    let (_, _, wav) = decode_all("gap_a.wav");
    let expected = &wav[11_025 * 2..];
    assert_eq!(played.frames(), 44_100 - 11_025);
    assert_eq!(
        max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]),
        0.0
    );
}

/// Verification against real music files (not part of the normal run):
///
///   ONEUM_REAL_DIR=/path/to/flacs cargo test --release --test audio_pipeline real_flac -- --ignored --nocapture
///
/// Every `.flac` in the folder is decoded completely and compared sample by sample with
/// what `ffmpeg` decodes; then the two shortest files are played back to back through
/// the engine and compared with their plain concatenation. Files are only read.
#[test]
#[ignore = "needs ONEUM_REAL_DIR and ffmpeg"]
fn real_flac_files_decode_and_join_exactly() {
    let Some(dir) = std::env::var_os("ONEUM_REAL_DIR").map(PathBuf::from) else {
        println!("ONEUM_REAL_DIR not set; skipping");
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("folder is readable")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("flac"))
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no .flac files in {}", dir.display());

    let decode = |path: &PathBuf| -> (u32, usize, Vec<f32>) {
        let mut dec = TrackDecoder::open(path).expect("file opens");
        let info = dec.info().clone();
        let (mut all, mut buf) = (Vec::new(), Vec::new());
        while dec.next(&mut buf).expect("file decodes") {
            all.extend_from_slice(&buf);
        }
        assert_eq!(dec.skipped_packets(), 0, "no damaged packets expected");
        (info.sample_rate, info.channels, all)
    };

    let mut decoded: Vec<(PathBuf, u32, Vec<f32>)> = Vec::new();
    let mut total_seconds = 0.0;
    for path in &files {
        let (rate, channels, pcm) = decode(path);
        assert_eq!(channels, 2, "stereo expected");
        let reference = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-f", "s16le", "-acodec", "pcm_s16le", "-"])
            .output()
            .expect("ffmpeg runs");
        assert!(reference.status.success(), "ffmpeg failed on a file");
        let reference: Vec<i16> = reference
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        assert_eq!(
            pcm.len(),
            reference.len(),
            "sample count differs from ffmpeg"
        );
        let mismatches = pcm
            .iter()
            .zip(&reference)
            .filter(|(a, b)| (**a * 32768.0).round() as i32 != i32::from(**b))
            .count();
        assert_eq!(mismatches, 0, "decoded samples differ from ffmpeg");
        let seconds = pcm.len() as f64 / 2.0 / f64::from(rate);
        total_seconds += seconds;
        println!(
            "REPORT real file #{}: {rate} Hz, {:.1} s, {} samples identical to ffmpeg",
            decoded.len() + 1,
            seconds,
            pcm.len()
        );
        decoded.push((path.clone(), rate, pcm));
    }
    println!(
        "REPORT {} files, {:.1} minutes decoded, all identical to ffmpeg",
        decoded.len(),
        total_seconds / 60.0
    );

    if decoded.len() < 2 {
        return;
    }
    // Gapless join of the two shortest files through the real feed/renderer path.
    decoded.sort_by_key(|(_, _, pcm)| pcm.len());
    let (first, second) = (&decoded[0], &decoded[1]);
    assert_eq!(
        first.1, second.1,
        "same sample rate expected for the join test"
    );
    let (mut engine, mut renderer) =
        Engine::new_offline(first.1, 1.0, ReplayGainSettings::default());
    let queue: Vec<TrackRequest> = [&first.0, &second.0]
        .iter()
        .enumerate()
        .map(|(i, path)| TrackRequest {
            item_id: i as u64 + 1,
            track_id: i as i64 + 1,
            path: (*path).clone(),
            replaygain: ReplayGainTags::default(),
            crossfade_ms: 0,
        })
        .collect();
    let slot = NextSlot::new();
    slot.set(NextTrack::Track(queue[1].clone()));
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    let played = pump(&mut engine, &mut renderer, &queue, &slot);
    let expected: Vec<f32> = first.2.iter().chain(second.2.iter()).copied().collect();
    assert_eq!(played.underruns, 0);
    assert_eq!(
        played.pcm.len(),
        expected.len(),
        "no frames added or lost across the boundary"
    );
    assert_eq!(
        played.started()[1].1 as usize,
        first.2.len() / 2,
        "boundary at the end of the first file"
    );
    let diff = max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]);
    assert_eq!(
        diff, 0.0,
        "joined playback differs from the two files back to back"
    );
    println!(
        "REPORT gapless join of two real files: {} frames, boundary at frame {}, identical to plain concatenation",
        expected.len() / 2,
        first.2.len() / 2
    );
}

/// Memory playback changes where the bytes come from and nothing else: every format
/// renders the very same samples as when it is streamed from the file, across a track
/// boundary and after a seek.
#[test]
fn memory_playback_renders_the_same_samples_as_streaming() {
    for ext in [
        "wav", "flac", "aiff", "alac.m4a", "mp3", "mp2", "aac.m4a", "ogg",
    ] {
        let (a, b) = (format!("gap_a.{ext}"), format!("gap_b.{ext}"));
        let names = [a.as_str(), b.as_str()];
        for (rate, start_ms) in [(44_100, 0), (44_100, 400), (48_000, 0)] {
            let streamed = play_at(
                &names,
                rate,
                start_ms,
                ReplayGainSettings::default(),
                ReplayGainTags::default(),
                1.0,
            );
            let memory = play_from_memory(&names, rate, start_ms);
            assert_eq!(
                memory.pcm.len(),
                streamed.pcm.len(),
                "{ext} at {rate} Hz from {start_ms} ms: length"
            );
            assert_eq!(
                max_abs_diff(&memory.pcm, &streamed.pcm),
                0.0,
                "{ext} at {rate} Hz from {start_ms} ms: samples"
            );
            assert_eq!(memory.underruns, 0);
            let in_memory: Vec<bool> = memory
                .events
                .iter()
                .filter_map(|e| match e {
                    EngineEvent::TrackStarted { info, .. } => Some(info.in_memory),
                    _ => None,
                })
                .collect();
            assert_eq!(
                in_memory,
                vec![true, true],
                "{ext}: both tracks from memory"
            );
            assert!(streamed.events.iter().all(|e| !matches!(
                e,
                EngineEvent::TrackStarted { info, .. } if info.in_memory
            )));
        }
    }
}

/// MPEG Layer II decodes to the tone that was encoded: right length (give or take the
/// codec's padding), right pitch, right level.
#[test]
fn mpeg_layer_2_plays() {
    let (rate, channels, pcm) = decode_all("gap_a.mp2");
    assert_eq!((rate, channels), (44_100, 2));
    let frames = pcm.len() / 2;
    assert!((44_100..=47_000).contains(&frames), "{frames} frames");
    let left: Vec<f32> = pcm.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
    // Away from the codec's start-up: the 441 Hz tone at its level.
    let middle = &left[8_820..39_690];
    assert!((rms(middle) - TONE_RMS).abs() < 0.01, "rms {}", rms(middle));
    let crossings = middle
        .windows(2)
        .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
        .count();
    let hz = crossings as f32 / (middle.len() as f32 / 44_100.0);
    assert!((hz - 441.0).abs() < 3.0, "{hz} Hz");
    let played = play(&["gap_a.mp2", "gap_b.mp2"], 48_000);
    assert_eq!(played.underruns, 0);
    assert!(played.failures().is_empty(), "{:?}", played.failures());
}

/// Writes a 16-bit stereo WAV with the same samples on both channels.
fn write_wav(path: &std::path::Path, rate: u32, samples: &[i16]) {
    let data_len = (samples.len() * 4) as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("wav written");
}

/// Plays one file given by path at `rate`.
fn play_file(path: &std::path::Path, rate: u32) -> Played {
    play_file_at(path, rate, 0)
}

/// Plays one file given by path at `rate`, from `start_ms` on.
fn play_file_at(path: &std::path::Path, rate: u32, start_ms: u64) -> Played {
    let (mut engine, mut renderer) = Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
    let queue = [TrackRequest {
        item_id: 1,
        track_id: 1,
        path: path.to_path_buf(),
        replaygain: ReplayGainTags::default(),
        crossfade_ms: 0,
    }];
    let slot = NextSlot::new();
    slot.set(NextTrack::End);
    engine
        .start_feed(queue[0].clone(), start_ms, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

/// Everything in `signal` that is not the sine of `freq` Hz, relative to that sine, in dB.
fn distortion_db(signal: &[f32], rate: u32, freq: f64) -> f64 {
    let w = freq * std::f64::consts::TAU / f64::from(rate);
    let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (k, &v) in signal.iter().enumerate() {
        let (s, c) = (k as f64 * w).sin_cos();
        ss += s * s;
        cc += c * c;
        sc += s * c;
        xs += f64::from(v) * s;
        xc += f64::from(v) * c;
    }
    let det = ss * cc - sc * sc;
    let a = (xs * cc - xc * sc) / det;
    let b = (xc * ss - xs * sc) / det;
    let rest: f64 = signal
        .iter()
        .enumerate()
        .map(|(k, &v)| {
            let (s, c) = (k as f64 * w).sin_cos();
            (f64::from(v) - a * s - b * c).powi(2)
        })
        .sum();
    10.0 * (rest / signal.len() as f64 / ((a * a + b * b) / 2.0)).log10()
}

#[test]
fn peaks_between_the_samples_are_not_clipped_when_the_rate_is_converted() {
    // The textbook inter-sample over: a tone at a quarter of the sample rate whose
    // samples all sit at full scale, 45° away from its crests. The file never exceeds
    // full scale; the wave it describes does, by 3 dB.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("intersample.wav");
    let pattern = [i16::MAX, i16::MAX, -i16::MAX, -i16::MAX];
    let samples: Vec<i16> = pattern.iter().copied().cycle().take(2 * 44_100).collect();
    write_wav(&path, 44_100, &samples);

    // At its own rate the file goes out untouched: nothing to protect, bit for bit.
    let own = play_file(&path, 44_100);
    assert_eq!(own.limited, 0);
    assert_eq!(own.frames(), samples.len());
    let expected: Vec<f32> = samples.iter().map(|s| f32::from(*s) / 32_768.0).collect();
    assert_eq!(
        max_abs_diff(&own.left()[FADE_GUARD..], &expected[FADE_GUARD..]),
        0.0
    );

    // Converted to 48 kHz the crests come out. They are brought down to full scale
    // instead of being cut off: what is heard is still the tone.
    let converted = play_file(&path, 48_000);
    assert_eq!(converted.frames(), 2 * 48_000);
    assert_eq!(converted.underruns, 0);
    assert!(converted.limited > 48_000, "limited {}", converted.limited);
    let left = converted.left();
    let peak = left.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(peak <= 1.0 && peak > 0.99, "peak {peak}");
    let settled = &left[48_000..2 * 48_000 - 4_800];
    let limited_db = distortion_db(settled, 48_000, 11_025.0);
    assert!(limited_db < -50.0, "distortion {limited_db:.1} dB");
    // What a device does with the same samples when nothing protects them.
    let unprotected: Vec<f32> = settled
        .iter()
        .map(|s| (s * std::f32::consts::SQRT_2).clamp(-1.0, 1.0))
        .collect();
    let clipped_db = distortion_db(&unprotected, 48_000, 11_025.0);
    assert!(
        clipped_db > limited_db + 25.0,
        "clipped {clipped_db:.1} dB, limited {limited_db:.1} dB"
    );
}

#[test]
fn gain_above_full_scale_is_limited_not_clipped() {
    // ReplayGain asks for +12 dB and clipping prevention is switched off: the tone
    // would peak at 1.41.
    let tags = ReplayGainTags {
        track_gain_db: Some(12.0),
        track_peak: Some(AMP),
        ..Default::default()
    };
    let rg = ReplayGainSettings {
        mode: ReplayGainMode::Track,
        preamp_db: 0.0,
        prevent_clipping: false,
    };
    let played = play_at(&["gap_a.wav"], 44_100, 0, rg, tags, 1.0);
    assert!(played.limited > 0);
    let left = played.left();
    let peak = left.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(peak <= 1.0 && peak > 0.99, "peak {peak}");
    let settled = &left[left.len() / 2..left.len() - 4_410];
    let db = distortion_db(settled, 44_100, 441.0);
    assert!(db < -50.0, "distortion {db:.1} dB");

    // With gain that stays within full scale the limiter has nothing to do.
    let quiet = play_at(
        &["gap_a.wav"],
        44_100,
        0,
        ReplayGainSettings {
            prevent_clipping: true,
            ..rg
        },
        tags,
        1.0,
    );
    assert_eq!(quiet.limited, 0);
}

#[test]
fn a_track_played_from_its_beginning_is_the_file_from_the_very_first_sample() {
    // No fade-in over the start of a track: every sample, the first one included, is
    // the file's own.
    for name in ["gap_b.wav", "gap_b.flac", "gap_a.aiff", "gap_a.alac.m4a"] {
        let (rate, channels, expected) = decode_all(name);
        assert_eq!((rate, channels), (44_100, 2), "{name}");
        let played = play(&[name], 44_100);
        assert_eq!(played.limited, 0, "{name}");
        assert_eq!(played.pcm.len(), expected.len(), "{name}");
        assert!(
            played
                .pcm
                .iter()
                .zip(&expected)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "{name}: not bit for bit"
        );
    }
    assert!(
        decode_all("gap_b.wav").2[..200]
            .iter()
            .any(|s| s.abs() > 0.3),
        "the tone is at its crest within a millisecond: a fade would have shown"
    );

    // Starting in the middle of a track (a seek) is still faded in: no click.
    let seeked = play_at(
        &["gap_b.wav"],
        44_100,
        501,
        ReplayGainSettings::default(),
        ReplayGainTags::default(),
        1.0,
    );
    let (_, _, whole) = decode_all("gap_b.wav");
    let from = 22_094 * 2; // 501 ms, where the tone is well away from zero
    assert!(whole[from].abs() > 0.1, "{}", whole[from]);
    assert!(seeked.pcm[0].abs() < whole[from].abs() * 0.1);
    assert_eq!(
        max_abs_diff(
            &seeked.pcm[FADE_GUARD * 2..],
            &whole[from + FADE_GUARD * 2..]
        ),
        0.0
    );
}

/// Plays `name` at 44.1 kHz with the equalizer set to `eq`.
/// A parametric correction profile reaches the audio as its response says, and
/// without one (or with one that changes nothing) the file goes out untouched.
#[test]
fn a_correction_profile_changes_the_level_by_what_its_response_says() {
    use oneum::audio::PeqProfile;
    let play_corrected = |profile: Option<PeqProfile>| -> Played {
        let (mut engine, mut renderer) =
            Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
        engine.set_correction(profile);
        let queue = [request(1, "gap_a.wav")];
        let slot = NextSlot::new();
        slot.set(NextTrack::End);
        engine
            .start_feed(queue[0].clone(), 0, slot.clone())
            .expect("feed starts");
        engine.set_playing(true);
        pump(&mut engine, &mut renderer, &queue, &slot)
    };
    // The fixture is a 441 Hz tone. A profile as AutoEq writes them.
    let profile = PeqProfile::parse(
        "Test",
        "Preamp: -4.0 dB\n\
         Filter 1: ON LSC Fc 105 Hz Gain 4.0 dB Q 0.70\n\
         Filter 2: ON PK Fc 441 Hz Gain -5.0 dB Q 1.20\n\
         Filter 3: ON HSC Fc 8000 Hz Gain 3.0 dB Q 0.70\n",
    )
    .expect("parses");
    let (_, _, plain) = decode_all("gap_a.wav");
    let played = play_corrected(Some(profile.clone()));
    assert_eq!(played.pcm.len(), plain.len());
    assert_eq!(played.limited, 0);
    let settled = plain.len() / 2..plain.len() - 2000;
    let heard_db = 20.0 * (rms(&played.pcm[settled.clone()]) / rms(&plain[settled])).log10();
    let says_db = profile.response_db(44_100, 441.0);
    assert!((-10.0..-8.0).contains(&says_db), "{says_db}");
    assert!(
        (heard_db - says_db).abs() < 0.05,
        "heard {heard_db:.3} dB, the response says {says_db:.3} dB"
    );
    for nothing in [None, Some(PeqProfile::default())] {
        let played = play_corrected(nothing.clone());
        assert!(
            played
                .pcm
                .iter()
                .zip(&plain)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "{nothing:?}"
        );
    }
}

fn play_equalized(name: &str, eq: oneum::audio::EqSettings) -> Played {
    let (mut engine, mut renderer) =
        Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    engine.set_eq(eq);
    let queue = [request(1, name)];
    let slot = NextSlot::new();
    slot.set(NextTrack::End);
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

#[test]
fn the_equalizer_changes_the_level_by_what_its_curve_says() {
    use oneum::audio::EqSettings;
    use oneum::audio::eq::response_db;
    // The fixture is a 441 Hz tone; the 500 Hz band up by 6 dB, the pre-amp down by 2.
    let mut gains = [0.0; 10];
    gains[4] = 6.0;
    let eq = EqSettings {
        enabled: true,
        preamp_db: -2.0,
        gains_db: gains,
    };
    let (_, _, plain) = decode_all("gap_a.wav");
    let played = play_equalized("gap_a.wav", eq);
    assert_eq!(played.pcm.len(), plain.len());
    assert_eq!(played.limited, 0);
    let settled = plain.len() / 2..plain.len() - 2000;
    let heard_db = 20.0 * (rms(&played.pcm[settled.clone()]) / rms(&plain[settled])).log10();
    let curve_db = response_db(&eq, 44_100, 441.0);
    assert!((2.0..4.0).contains(&curve_db), "{curve_db}");
    assert!(
        (heard_db - curve_db).abs() < 0.05,
        "heard {heard_db:.3} dB, the curve says {curve_db:.3} dB"
    );

    // Switched on but with everything at 0 dB, and switched off with values set: the
    // file goes out untouched, from the first sample to the last.
    for nothing in [
        EqSettings {
            enabled: true,
            ..EqSettings::default()
        },
        EqSettings {
            enabled: false,
            ..eq
        },
    ] {
        let played = play_equalized("gap_a.wav", nothing);
        assert!(
            played
                .pcm
                .iter()
                .zip(&plain)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "{nothing:?}"
        );
    }
}

#[test]
fn a_boost_beyond_full_scale_is_limited_not_clipped() {
    // Everything around the tone up by 12 dB and the pre-amp up as well: the tone
    // (peak 0.35) would come out at more than four times full scale.
    let mut gains = [0.0; 10];
    gains[3] = 12.0;
    gains[4] = 12.0;
    let eq = oneum::audio::EqSettings {
        enabled: true,
        preamp_db: 12.0,
        gains_db: gains,
    };
    let played = play_equalized("gap_a.wav", eq);
    assert!(played.limited > 10_000, "limited {}", played.limited);
    let left = played.left();
    let peak = left.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(peak <= 1.0 && peak > 0.99, "peak {peak}");
    let settled = &left[left.len() / 2..left.len() - 4_410];
    let db = distortion_db(settled, 44_100, 441.0);
    assert!(db < -50.0, "distortion {db:.1} dB");
}

#[test]
fn crossfeed_reaches_the_audio_and_leaves_the_centre_almost_alone() {
    use oneum::audio::Crossfeed;
    let (_, _, plain) = decode_all("gap_a.wav");
    let (mut engine, mut renderer) =
        Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    engine.set_crossfeed(Crossfeed::Strong);
    let queue = [request(1, "gap_a.wav")];
    let slot = NextSlot::new();
    slot.set(NextTrack::End);
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    let played = pump(&mut engine, &mut renderer, &queue, &slot);
    assert_eq!(played.pcm.len(), plain.len());
    assert_eq!(played.limited, 0, "crossfeed never makes anything louder");
    // The fixture has the same tone on both channels (a sound in the middle): both
    // channels stay alike, and at 441 Hz the level drops by less than 2 dB.
    assert!(
        played
            .pcm
            .as_chunks::<2>()
            .0
            .iter()
            .all(|f| (f[0] - f[1]).abs() < 1e-6)
    );
    let settled = plain.len() / 2..plain.len() - 2000;
    let change_db = 20.0 * (rms(&played.pcm[settled.clone()]) / rms(&plain[settled])).log10();
    assert!((-2.0..-0.05).contains(&change_db), "{change_db:.3} dB");
}

/// Writes a 32-bit float stereo WAV (the same samples on both channels).
fn write_float_wav(path: &std::path::Path, rate: u32, samples: &[f32]) {
    let data_len = (samples.len() * 8) as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 8).to_le_bytes());
    bytes.extend_from_slice(&8u16.to_le_bytes());
    bytes.extend_from_slice(&32u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("wav written");
}

/// A float file can hold anything: numbers far outside the range, infinities, NaN.
/// None of it may reach the device, and none of it may stay behind in the equalizer
/// or the crossfeed and spoil the music that follows.
#[test]
fn garbage_in_a_float_file_does_not_poison_what_follows() {
    use oneum::audio::{Crossfeed, EqSettings};
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("garbage.wav");
    let rate = 44_100u32;
    let tone = |n: usize| 0.1 * (std::f32::consts::TAU * 1000.0 * n as f32 / rate as f32).sin();
    let mut samples: Vec<f32> = (0..rate as usize * 2).map(tone).collect();
    // A burst of garbage a quarter of a second in.
    let garbage = [
        3.0e38,
        -3.0e38,
        f32::INFINITY,
        f32::NAN,
        f32::NEG_INFINITY,
        1.0e30,
    ];
    for (k, bad) in garbage.iter().cycle().take(600).enumerate() {
        samples[11_025 + k] = *bad;
    }
    write_float_wav(&path, rate, &samples);

    let mut gains = [0.0; 10];
    gains[5] = 12.0; // 1 kHz up as far as it goes
    let eq = EqSettings {
        enabled: true,
        preamp_db: 0.0,
        gains_db: gains,
    };
    // At the file's rate and through the rate conversion.
    for out_rate in [44_100, 48_000] {
        let (mut engine, mut renderer) =
            Engine::new_offline(out_rate, 1.0, ReplayGainSettings::default());
        engine.set_eq(eq);
        engine.set_crossfeed(Crossfeed::Strong);
        let queue = [TrackRequest {
            item_id: 1,
            track_id: 1,
            path: path.clone(),
            replaygain: ReplayGainTags::default(),
            crossfade_ms: 0,
        }];
        let slot = NextSlot::new();
        slot.set(NextTrack::End);
        engine
            .start_feed(queue[0].clone(), 0, slot.clone())
            .expect("feed starts");
        engine.set_playing(true);
        let played = pump(&mut engine, &mut renderer, &queue, &slot);
        assert!(
            played.pcm.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "{out_rate} Hz: something that is not audio came out"
        );
        // The last half second is the tone again, at the level the equalizer and the
        // crossfeed give it: +12 dB at 1 kHz, a little off for the crossfeed.
        let left = played.left();
        let tail = &left[left.len() - out_rate as usize / 2..];
        let level_db = 20.0 * (rms(tail) / (0.1 / std::f32::consts::SQRT_2)).log10();
        assert!(
            (10.0..12.5).contains(&level_db),
            "{out_rate} Hz: the tone after the garbage is at {level_db:.2} dB"
        );
    }
}

// ----- multichannel files ------------------------------------------------------------------

/// Tone of each channel in the multichannel test files, in the standard channel order
/// (FL FR FC LFE, then the surrounds).
const CHANNEL_TONES: [f64; 8] = [300.0, 500.0, 700.0, 60.0, 1100.0, 1300.0, 1700.0, 1900.0];

fn have_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-version"])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Whether the ffmpeg installed here can write Opus with more than two channels: its
/// own Opus encoder writes two at most, more need the libopus one, which not every
/// build of ffmpeg has.
fn have_libopus() -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|line| line.split_whitespace().nth(1) == Some("libopus"))
        })
}

/// Writes a file whose channels each carry their own tone at −14 dBFS.
fn write_multichannel(path: &std::path::Path, layout: &str, channels: usize, codec: &[&str]) {
    let tones: Vec<String> = CHANNEL_TONES[..channels]
        .iter()
        .map(|f| format!("0.2*sin(2*PI*{f}*t)"))
        .collect();
    let source = format!(
        "aevalsrc={}:channel_layout={layout}:sample_rate=48000:duration=4",
        tones.join("|")
    );
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
        .args(codec)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg could not write {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Amplitude of the sine of `freq` in one channel of interleaved audio.
fn tone_amplitude(samples: &[f32], channels: usize, channel: usize, rate: u32, freq: f64) -> f64 {
    let (mut re, mut im, mut n) = (0.0f64, 0.0f64, 0usize);
    // Skip the first and last half second: codec delay and filter ringing.
    let frames = samples.len() / channels;
    for i in rate as usize / 2..frames.saturating_sub(rate as usize / 2) {
        let phase = 2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate);
        let s = f64::from(samples[i * channels + channel]);
        re += s * phase.cos();
        im += s * phase.sin();
        n += 1;
    }
    2.0 * (re * re + im * im).sqrt() / n.max(1) as f64
}

fn decode_file(path: &std::path::Path) -> (u32, usize, Vec<f32>) {
    let mut decoder = TrackDecoder::open(path).expect("opens");
    let (rate, channels) = (decoder.info().sample_rate, decoder.info().channels);
    let (mut all, mut buf) = (Vec::new(), Vec::new());
    while decoder.next(&mut buf).expect("decodes") {
        all.extend_from_slice(&buf);
    }
    (rate, channels, all)
}

/// A file of more than two channels to make: its name, ffmpeg's name for the layout,
/// the number of channels and what ffmpeg is told to encode it with.
type MultichannelFormat = (&'static str, &'static str, usize, &'static [&'static str]);

/// The formats that can hold more than two channels and that the decoder plays.
///
/// The Opus files are written with the channel mapping of surround sound named
/// (family 1): it stores the channels in an order of its own (FL FC FR, the
/// surrounds, the LFE last), which is what these rows are here for.
///
/// Opus does not give back the samples it was given. At these bit rates it still
/// stays within what the tests below allow the other formats, so nothing is asked
/// less exactly of it. Measured with libopus 1.6.1 (ffmpeg 9.0.2), with what is
/// allowed in brackets: a channel holds its own tone within 0.0017 of the 0.2 it
/// was written at (0.005) and 0.0009 of another channel's tone at most (0.002); in
/// the mix a tone is within 0.0004 of where it belongs (0.002); through the virtual
/// speakers the centre differs by 0.00003 between the ears (0.0001).
const MULTICHANNEL_FORMATS: [MultichannelFormat; 9] = [
    ("51.flac", "5.1", 6, &["-c:a", "flac"]),
    ("51.wav", "5.1", 6, &["-c:a", "pcm_s16le"]),
    ("51side.wav", "5.1(side)", 6, &["-c:a", "pcm_s24le"]),
    ("51.aiff", "5.1", 6, &["-c:a", "pcm_s16be"]),
    ("51.alac.m4a", "5.1", 6, &["-c:a", "alac"]),
    ("71.flac", "7.1", 8, &["-c:a", "flac"]),
    ("71.wav", "7.1", 8, &["-c:a", "pcm_s16le"]),
    (
        "51.opus",
        "5.1",
        6,
        &["-c:a", "libopus", "-b:a", "256k", "-mapping_family", "1"],
    ),
    (
        "71.opus",
        "7.1",
        8,
        &["-c:a", "libopus", "-b:a", "384k", "-mapping_family", "1"],
    ),
];

/// Those of [`MULTICHANNEL_FORMATS`] the ffmpeg installed here can write: all of
/// them, or all but the Opus ones (with a note) where it has no libopus encoder.
fn multichannel_formats() -> Vec<MultichannelFormat> {
    let opus = have_libopus();
    if !opus {
        eprintln!("note: the Opus files are skipped, ffmpeg has no libopus encoder");
    }
    MULTICHANNEL_FORMATS
        .into_iter()
        .filter(|(name, ..)| opus || !name.ends_with(".opus"))
        .collect()
}

/// 5.1 and 7.1 files come out of the decoder with their channels in the standard
/// order (FL FR FC LFE, surrounds), whatever order the format stores them in — the
/// down-mix depends on it.
#[test]
fn multichannel_files_are_decoded_in_the_standard_channel_order() {
    if !have_ffmpeg() {
        eprintln!("note: skipped, ffmpeg is not installed");
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    for (name, layout, channels, codec) in multichannel_formats() {
        let path = dir.path().join(name);
        write_multichannel(&path, layout, channels, codec);
        let (rate, decoded_channels, audio) = decode_file(&path);
        assert_eq!((rate, decoded_channels), (48_000, channels), "{name}");
        assert_eq!(audio.len() / channels, 4 * 48_000, "{name}");
        assert_every_channel_holds_its_own_tone(name, &audio, channels, rate);
    }
}

/// Every channel of a file written by [`write_multichannel`] and decoded holds the
/// tone it was given, and the tone of no other channel.
fn assert_every_channel_holds_its_own_tone(name: &str, audio: &[f32], channels: usize, rate: u32) {
    for channel in 0..channels {
        for (tone_of, tone) in CHANNEL_TONES[..channels].iter().enumerate() {
            let amplitude = tone_amplitude(audio, channels, channel, rate, *tone);
            if tone_of == channel {
                assert!(
                    (amplitude - 0.2).abs() < 0.005,
                    "{name}: channel {channel} holds its own tone at {amplitude:.3}"
                );
            } else {
                assert!(
                    amplitude < 0.002,
                    "{name}: channel {channel} holds the tone of channel {tone_of} ({amplitude:.4})"
                );
            }
        }
    }
}

/// Opus stores three, five, six, seven and eight channels in an order of its own (FL
/// FC FR, the surrounds, the LFE last) and four in the standard one: every number of
/// channels comes out of the decoder in the standard order, from every kind of file
/// Opus is read from. (Matroska names no positions for the channels, and neither it
/// nor MP4 says how much of the first and the last packet is music: the length is
/// not asked for here.)
#[test]
fn opus_of_any_number_of_channels_is_decoded_in_the_standard_channel_order() {
    if !have_ffmpeg() || !have_libopus() {
        eprintln!("note: skipped, ffmpeg with a libopus encoder is not installed");
        return;
    }
    const OPUS: &[&str] = &["-c:a", "libopus", "-b:a", "384k", "-mapping_family", "1"];
    let dir = tempfile::tempdir().expect("temp dir");
    for (name, layout, channels) in [
        ("30.opus", "3.0", 3),
        ("quad.opus", "quad", 4),
        ("50.opus", "5.0", 5),
        ("61.opus", "6.1", 7),
        ("51.opus.mka", "5.1", 6),
        ("71.opus.mka", "7.1", 8),
        ("51.opus.mp4", "5.1", 6),
    ] {
        let path = dir.path().join(name);
        write_multichannel(&path, layout, channels, OPUS);
        let (rate, decoded_channels, audio) = decode_file(&path);
        assert_eq!((rate, decoded_channels), (48_000, channels), "{name}");
        assert_every_channel_holds_its_own_tone(name, &audio, channels, rate);
        // From another place in the file too: the decoder begins anew there, and
        // what it decodes in front of the place is left out.
        let mut decoder = TrackDecoder::open(&path).expect("opens");
        decoder.seek(48_000).expect("seeks");
        let (mut rest, mut piece) = (Vec::new(), Vec::new());
        while decoder.next(&mut piece).expect("decodes") {
            rest.extend_from_slice(&piece);
        }
        assert!(rest.len() / channels >= 3 * 48_000, "{name}");
        let sought = format!("{name}, sought in");
        assert_every_channel_holds_its_own_tone(&sought, &rest, channels, rate);
    }
}

/// What is played of a multichannel file: front left and right, the centre and the
/// surrounds mixed in 3 dB down, the LFE left out, and the sum scaled so that it cannot
/// exceed full scale. The loudness the app measures for the file is that of this mix,
/// and an independent scanner given the same mix reads the same.
#[test]
fn multichannel_files_are_mixed_down_as_documented_and_measured_as_played() {
    use oneum::audio::loudness::{Meter, measure_file};
    use std::sync::atomic::AtomicBool;

    if !have_ffmpeg() {
        eprintln!("note: skipped, ffmpeg is not installed");
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let c = std::f64::consts::FRAC_1_SQRT_2;
    for (name, layout, channels, codec) in multichannel_formats() {
        let path = dir.path().join(name);
        write_multichannel(&path, layout, channels, codec);
        let played = play_file(&path, 48_000);
        assert_eq!(played.underruns, 0, "{name}");
        assert_eq!(played.limited, 0, "{name}: the mix stays within full scale");
        assert_eq!(played.frames(), 4 * 48_000, "{name}");
        let surrounds = (channels - 4) / 2;
        let norm = 1.0 / (1.0 + c + c * surrounds as f64);
        // Expected amplitude of each channel's tone in the left and the right output.
        for (index, tone) in CHANNEL_TONES[..channels].iter().enumerate() {
            let weight = match index {
                0 | 1 => 1.0,
                3 => 0.0,
                _ => c,
            };
            let (in_left, in_right) = match index {
                2 => (true, true),
                3 => (false, false),
                i => (i % 2 == 0, i % 2 == 1),
            };
            for (side, present) in [(0, in_left), (1, in_right)] {
                let expected = if present { 0.2 * weight * norm } else { 0.0 };
                let amplitude = tone_amplitude(&played.pcm, 2, side, 48_000, *tone);
                assert!(
                    (amplitude - expected).abs() < 0.002,
                    "{name}: tone of channel {index} on output {side}: {amplitude:.4}, expected {expected:.4}"
                );
            }
        }

        // Measured as played.
        let never = AtomicBool::new(false);
        let measured = measure_file(&path, &never)
            .expect("decodes")
            .expect("not cancelled");
        let mut meter = Meter::new(48_000);
        meter.push(&played.pcm);
        let of_output = meter.finish();
        let (file, output) = (
            measured.loudness().expect("not silent"),
            of_output.loudness().expect("not silent"),
        );
        assert!(
            (file - output).abs() < 0.05,
            "{name}: {file:.2} vs {output:.2}"
        );
        assert!((measured.peak - of_output.peak).abs() < 0.002, "{name}");

        // ffmpeg, told to make the same mix, reads the same loudness.
        let side = |own: usize, extra: &[usize]| {
            let mut terms = vec![format!("{norm:.6}*c{own}"), format!("{:.6}*c2", c * norm)];
            terms.extend(extra.iter().map(|i| format!("{:.6}*c{i}", c * norm)));
            terms.join("+")
        };
        let (left_extra, right_extra): (&[usize], &[usize]) = if channels == 6 {
            (&[4], &[5])
        } else {
            (&[4, 6], &[5, 7])
        };
        let filter = format!(
            "pan=stereo|c0={}|c1={},ebur128=framelog=quiet",
            side(0, left_extra),
            side(1, right_extra)
        );
        let output = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-hide_banner", "-i"])
            .arg(&path)
            .args(["-filter:a", &filter, "-f", "null", "-"])
            .output()
            .expect("run ffmpeg");
        let log = String::from_utf8_lossy(&output.stderr);
        let theirs: f64 = log
            .rsplit("Integrated loudness:")
            .next()
            .and_then(|summary| summary.split("I:").nth(1))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("{name}: no loudness in ffmpeg's output: {log}"));
        assert!(
            (file - theirs).abs() <= 0.11,
            "{name}: {file:.2} LUFS here, {theirs:.1} LUFS by ffmpeg"
        );
    }
}

/// Tone of each channel in a file written by [`write_wav_of_tones`]. None of them is
/// low: a low tone is heard as loud in both ears wherever its speaker stands.
const PLAIN_TONES: [f64; 8] = [300.0, 500.0, 700.0, 900.0, 1100.0, 1300.0, 1700.0, 1900.0];

/// Writes a 16-bit WAV file of two seconds at 48 kHz whose channels each carry their
/// own tone of [`PLAIN_TONES`] at −14 dBFS. `positions`: `None` for a plain header
/// (format tag 1), which says how many channels there are and not where their
/// speakers stand; a mask of positions for the extensible header that names them.
fn write_wav_of_tones(path: &std::path::Path, channels: usize, positions: Option<u32>) {
    let (rate, frames) = (48_000u32, 2 * 48_000usize);
    let block = channels * 2;
    let data_len = (frames * block) as u32;
    let fmt_len: u32 = if positions.is_some() { 40 } else { 16 };
    let mut bytes = Vec::with_capacity(28 + fmt_len as usize + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(20 + fmt_len + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&fmt_len.to_le_bytes());
    // PCM, or "extensible": what the samples are is then told further down.
    let tag: u16 = if positions.is_some() { 0xFFFE } else { 1 };
    bytes.extend_from_slice(&tag.to_le_bytes());
    bytes.extend_from_slice(&(channels as u16).to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * block as u32).to_le_bytes());
    bytes.extend_from_slice(&(block as u16).to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    if let Some(mask) = positions {
        bytes.extend_from_slice(&22u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(&mask.to_le_bytes());
        // The identifier of PCM samples.
        bytes.extend_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38,
            0x9B, 0x71,
        ]);
    }
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for n in 0..frames {
        for tone in &PLAIN_TONES[..channels] {
            let phase = 2.0 * std::f64::consts::PI * tone * n as f64 / f64::from(rate);
            let sample = (0.2 * phase.sin() * 32_768.0).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
    }
    std::fs::write(path, bytes).expect("wav written");
}

/// How loud the tone of each channel of a file written by [`write_wav_of_tones`] is
/// in the left and in the right of what was played.
fn tones_in(played: &Played, channels: usize) -> Vec<(f64, f64)> {
    PLAIN_TONES[..channels]
        .iter()
        .map(|tone| {
            (
                tone_amplitude(&played.pcm, 2, 0, 48_000, *tone),
                tone_amplitude(&played.pcm, 2, 1, 48_000, *tone),
            )
        })
        .collect()
}

/// A WAV file with a plain header says how many channels it has and not where their
/// speakers stand; the reader of such a file counts positions off from the first
/// (front left, front right, centre, LFE and so on). Those are not taken for the
/// file's own: the channels are placed by their number. Four are a pair in front and
/// a pair behind, as such files are in practice, and every channel is heard, each on
/// its own side (by the positions counted off, the third came from the middle and
/// the fourth, as the LFE, was left out). So it is with every number of channels, in
/// the plain mix and through the virtual speakers, and with a header that could
/// name positions and names none.
#[test]
fn channels_a_file_names_no_positions_for_are_placed_by_their_number() {
    let dir = tempfile::tempdir().expect("temp dir");
    let files = (3..=8)
        .map(|channels| (format!("plain{channels}.wav"), channels, None))
        .chain([("no_positions4.wav".to_string(), 4, Some(0))]);
    for (name, channels, positions) in files {
        let path = dir.path().join(&name);
        write_wav_of_tones(&path, channels, positions);
        // How much of each channel the mix by the number of channels puts to the
        // left and to the right.
        let by_number: Vec<(f64, f64)> = (0..channels)
            .map(|channel| {
                let mut frame = vec![0.0f32; channels];
                frame[channel] = 1.0;
                let mut sides = Vec::new();
                oneum::audio::dsp::to_stereo(&frame, channels, &mut sides);
                (f64::from(sides[0]), f64::from(sides[1]))
            })
            .collect();
        if channels == 4 {
            // A pair in front and a pair behind: half of each channel, on its side.
            assert_eq!(by_number, [(0.5, 0.0), (0.0, 0.5), (0.5, 0.0), (0.0, 0.5)]);
        }
        let played = play_file(&path, 48_000);
        assert_eq!(played.underruns, 0, "{name}");
        assert_eq!(played.limited, 0, "{name}");
        assert_eq!(played.frames(), 2 * 48_000, "{name}");
        let in_mix = tones_in(&played, channels);
        let expected: Vec<(f64, f64)> = by_number.iter().map(|(l, r)| (0.2 * l, 0.2 * r)).collect();
        assert!(
            in_mix
                .iter()
                .zip(&expected)
                .all(|(a, b)| (a.0 - b.0).abs() < 0.002 && (a.1 - b.1).abs() < 0.002),
            "{name}: the channels' tones are in the mix (left, right) at {in_mix:.4?}, expected at {expected:.4?}"
        );

        // Through the virtual speakers every channel is heard from the side the
        // mix puts it to.
        let heard = play_set_up(std::slice::from_ref(&path), 48_000, 0, |engine| {
            engine.set_spatial(true)
        });
        // (The file's frames, and what the speakers still give of its end.)
        let tail = oneum::audio::spatial::Renderer::new(48_000, channels, None)
            .expect("speakers for these channels")
            .tail_frames();
        assert_eq!(heard.frames(), 2 * 48_000 + tail, "{name}");
        // (The tones are measured over the file's own frames, a whole number of
        // their periods: with the end of the sound behind them, a little of each
        // tone would be taken for another.)
        let mut heard = heard;
        heard.pcm.truncate(2 * 48_000 * 2);
        let in_ears = tones_in(&heard, channels);
        for (index, ((left, right), (to_left, to_right))) in
            in_ears.iter().zip(&by_number).enumerate()
        {
            let what = format!(
                "{name}: channel {index} through the speakers: {left:.4} left, {right:.4} right; all of them: {in_ears:.4?}"
            );
            if (*to_left, *to_right) == (0.0, 0.0) {
                assert!(*left < 0.002 && *right < 0.002, "{what}");
            } else if to_left == to_right {
                assert!((left - right).abs() < 1e-4 && *left > 0.01, "{what}");
            } else if to_left > to_right {
                assert!(*left > right * 1.08 && *right > 0.005, "{what}");
            } else {
                assert!(*right > left * 1.08 && *left > 0.005, "{what}");
            }
        }
    }
}

/// Core Audio (CAF) and QuickTime files of PCM get positions counted off from the
/// first as well, whatever layout such a file names: the reader of the first knows
/// few layouts (not two pairs, and not 7.1 as ffmpeg writes it), the reader of the
/// second reads none. Two pairs are played as two pairs there too, and the side
/// speakers of 7.1 from the sides (counted off, the seventh and the eighth channel
/// stood in front, between the centre and the front pair).
#[test]
fn channels_of_core_audio_and_quicktime_files_are_placed_by_their_number() {
    if !have_ffmpeg() {
        eprintln!("note: skipped, ffmpeg is not installed");
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    for name in ["quad.caf", "quad.mov"] {
        let path = dir.path().join(name);
        write_multichannel(&path, "quad", 4, &["-c:a", "pcm_s16le"]);
        let played = play_file(&path, 48_000);
        assert_eq!(played.frames(), 4 * 48_000, "{name}");
        let in_mix: Vec<(f64, f64)> = CHANNEL_TONES[..4]
            .iter()
            .map(|tone| {
                (
                    tone_amplitude(&played.pcm, 2, 0, 48_000, *tone),
                    tone_amplitude(&played.pcm, 2, 1, 48_000, *tone),
                )
            })
            .collect();
        // Half of each channel, on its side.
        let expected = [(0.1, 0.0), (0.0, 0.1), (0.1, 0.0), (0.0, 0.1)];
        assert!(
            in_mix
                .iter()
                .zip(&expected)
                .all(|(a, b)| (a.0 - b.0).abs() < 0.002 && (a.1 - b.1).abs() < 0.002),
            "{name}: the channels' tones are in the mix (left, right) at {in_mix:.4?}, expected at {expected:.4?}"
        );
    }
    // 7.1: the same speakers as for a WAV file of the same samples, which names them.
    let named = dir.path().join("71.wav");
    write_multichannel(&named, "7.1", 8, &["-c:a", "pcm_s16le"]);
    let expected = through_speakers(&named);
    for name in ["71.caf", "71.mov"] {
        let path = dir.path().join(name);
        write_multichannel(&path, "7.1", 8, &["-c:a", "pcm_s16le"]);
        let heard = through_speakers(&path);
        assert_eq!(heard.len(), expected.len(), "{name}");
        let apart = max_abs_diff(&heard, &expected);
        assert!(
            apart < 1e-6,
            "{name}: through the speakers it is {apart} from the file that names them"
        );
    }
}

/// Positions a file does name are its own: four channels named front left, front
/// right, centre and rear centre are mixed with the third and the fourth on both
/// sides, where four without positions are two pairs.
#[test]
fn channels_a_file_names_positions_for_are_placed_where_it_says() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("front_and_centres.wav");
    // The mask of a WAV file: FL, FR, FC and BC.
    write_wav_of_tones(&path, 4, Some(0x107));
    let played = play_file(&path, 48_000);
    assert_eq!(played.frames(), 2 * 48_000);
    let c = std::f64::consts::FRAC_1_SQRT_2;
    // Brought down together so that a side cannot exceed full scale.
    let norm = 1.0 / (1.0 + c + 0.5);
    let expected = [
        (0.2 * norm, 0.0),
        (0.0, 0.2 * norm),
        (0.2 * c * norm, 0.2 * c * norm),
        (0.2 * 0.5 * norm, 0.2 * 0.5 * norm),
    ];
    let in_mix = tones_in(&played, 4);
    assert!(
        in_mix
            .iter()
            .zip(&expected)
            .all(|(a, b)| (a.0 - b.0).abs() < 0.002 && (a.1 - b.1).abs() < 0.002),
        "the channels' tones are in the mix (left, right) at {in_mix:.4?}, expected at {expected:.4?}"
    );
}

/// DSD files from one continuous stream, cut in two (`a` ends on a whole PCM frame),
/// and the stream whole: written to a temporary folder.
fn dsd_pair(dir: &std::path::Path, hz: f64) -> (PathBuf, PathBuf, PathBuf, u64) {
    use oneum::audio::dsd::encode::{Modulator, dff, dsf};
    let rate = 2_822_400u32;
    let samples_a: u64 = 32 * 30_000; // 30,000 PCM frames
    let samples_b: u64 = 1_200_000;
    let mut m = Modulator::new();
    for n in 0..samples_a + samples_b {
        m.push(0.45 * (2.0 * std::f64::consts::PI * hz * n as f64 / f64::from(rate)).sin());
    }
    let bits = m.finish();
    let cut = (samples_a / 8) as usize;
    let (a, b) = (bits[..cut].to_vec(), bits[cut..].to_vec());
    let paths = (dir.join("a.dsf"), dir.join("b.dff"), dir.join("whole.dsf"));
    std::fs::write(&paths.0, dsf(rate, &[a.clone(), a], samples_a, None)).unwrap();
    std::fs::write(&paths.1, dff(rate, &[b.clone(), b], None)).unwrap();
    std::fs::write(
        &paths.2,
        dsf(rate, &[bits.clone(), bits], samples_a + samples_b, None),
    )
    .unwrap();
    (paths.0, paths.1, paths.2, samples_a / 32)
}

/// Two DSD songs in a row play as the one stream they were cut from: the decode thread
/// gives the first song's last frames the second song's first bits, and the second
/// song starts from the first one's history. At the device's rate (88.2 kHz), through
/// the resampler (48 kHz) and from memory.
#[test]
fn dsd_songs_in_a_row_play_as_one_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, whole, frames_a) = dsd_pair(dir.path(), 1_000.0);
    let names = [a.to_str().unwrap(), b.to_str().unwrap()];
    let one = [whole.to_str().unwrap()];
    for rate in [88_200, 48_000] {
        let joined = play(&names, rate);
        let reference = play(&one, rate);
        assert_eq!(joined.underruns, 0);
        assert_eq!(
            joined.frames(),
            reference.frames(),
            "{rate}: no frames added or lost"
        );
        let boundary = if rate == 88_200 {
            frames_a
        } else {
            // The resampler counts the boundary in output frames.
            joined.started()[1].1
        };
        assert_eq!(joined.started()[0], (1, 0));
        assert_eq!(joined.started()[1].0, 2);
        if rate == 88_200 {
            assert_eq!(joined.started()[1].1, boundary);
        }
        let diff = max_abs_diff(
            &joined.pcm[FADE_GUARD * 2..],
            &reference.pcm[FADE_GUARD * 2..],
        );
        assert!(diff < 1e-6, "{rate}: {diff} off the continuous stream");
        // The level is the stream's, across the boundary too.
        let at = boundary as usize * 2;
        let around = &joined.pcm[at - 2_000..at + 2_000];
        let peak = around.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - 0.45).abs() < 0.01, "{rate}: {peak}");
    }
    let from_memory = play_from_memory(&names, 88_200, 0);
    let reference = play(&one, 88_200);
    let diff = max_abs_diff(
        &from_memory.pcm[FADE_GUARD * 2..],
        &reference.pcm[FADE_GUARD * 2..],
    );
    assert!(diff < 1e-6, "memory playback: {diff}");
}

/// A DSD song followed by a PCM song, or alone, ends as decoding it alone does (its
/// last frames completed with silence), and seeking into a DSD song lands on the frame.
#[test]
fn dsd_ends_cleanly_before_other_music_and_seeks_to_the_frame() {
    let dir = tempfile::tempdir().unwrap();
    let (a, _, _, frames_a) = dsd_pair(dir.path(), 2_000.0);
    let mut alone = TrackDecoder::open(&a).unwrap();
    let mut expected = Vec::new();
    let mut chunk = Vec::new();
    while alone.next(&mut chunk).unwrap() {
        expected.extend_from_slice(&chunk);
    }
    assert_eq!(expected.len() as u64, 2 * frames_a);
    let wav = fixture("tone_48k.wav");
    let played = play(&[a.to_str().unwrap(), wav.to_str().unwrap()], 88_200);
    assert_eq!(played.started()[1], (2, frames_a));
    let diff = max_abs_diff(
        &played.pcm[FADE_GUARD * 2..frames_a as usize * 2],
        &expected[FADE_GUARD * 2..],
    );
    assert!(diff < 1e-6, "{diff}");
    // From 0.2 s in.
    let seeked = play_at(
        &[a.to_str().unwrap()],
        88_200,
        200,
        ReplayGainSettings::default(),
        ReplayGainTags::default(),
        1.0,
    );
    let from = 88_200 / 5;
    assert_eq!(seeked.frames() as u64, frames_a - from as u64);
    // A seek fades in; at 88.2 kHz the fade covers twice the frames it does at 44.1.
    let guard = 2 * FADE_GUARD;
    let diff = max_abs_diff(&seeked.pcm[guard * 2..], &expected[(from + guard) * 2..]);
    assert!(diff < 1e-6, "seek: {diff}");
}

/// Against an independent decoder: ffmpeg's DSD decoder (another filter design) reads
/// the same DSF and DSDIFF files to the same tones, at the same level, at the same time
/// and in the same channels. Skipped without ffmpeg.
#[test]
fn dsd_agrees_with_ffmpegs_decoder() {
    use oneum::audio::dsd::encode::{Modulator, dff, dsf};
    use std::process::Command;
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        eprintln!("note: dsd_agrees_with_ffmpegs_decoder skipped: no ffmpeg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rate = 2_822_400u32;
    let samples = u64::from(rate); // one second
    let tone = |hz: f64, level: f64| {
        let mut m = Modulator::new();
        for n in 0..samples {
            m.push(level * (2.0 * std::f64::consts::PI * hz * n as f64 / f64::from(rate)).sin());
        }
        m.finish()
    };
    let (left, right) = (tone(1_000.0, 0.45), tone(5_000.0, 0.2));
    for (name, bytes) in [
        (
            "x.dsf",
            dsf(rate, &[left.clone(), right.clone()], samples, None),
        ),
        ("x.dff", dff(rate, &[left.clone(), right.clone()], None)),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let out = dir.path().join(format!("{name}.f32"));
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&path)
            .args(["-ar", "88200", "-f", "f32le", "-c:a", "pcm_f32le"])
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg reads {name}");
        let theirs: Vec<f32> = std::fs::read(&out)
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        let mut ours = Vec::new();
        let mut dec = TrackDecoder::open(&path).unwrap();
        let mut chunk = Vec::new();
        while dec.next(&mut chunk).unwrap() {
            ours.extend_from_slice(&chunk);
        }
        // Amplitude and phase of a tone in one channel, over the middle half second.
        let measure = |pcm: &[f32], channel: usize, hz: f64| {
            let w = 2.0 * std::f64::consts::PI * hz / 88_200.0;
            let (mut s, mut c) = (0.0, 0.0);
            let range = 22_050..66_150;
            for n in range.clone() {
                let y = f64::from(pcm[n * 2 + channel]);
                s += y * (w * n as f64).sin();
                c += y * (w * n as f64).cos();
            }
            let len = range.len() as f64;
            let (a, b) = (2.0 * s / len, 2.0 * c / len);
            (a.hypot(b), b.atan2(a))
        };
        let mut delays = Vec::new();
        for (channel, hz, level) in [(0, 1_000.0, 0.45), (1, 5_000.0, 0.2)] {
            let (ours_amp, ours_phase) = measure(&ours, channel, hz);
            let (their_amp, their_phase) = measure(&theirs, channel, hz);
            let db = 20.0 * (ours_amp / their_amp).log10();
            let us = (ours_phase - their_phase) / (2.0 * std::f64::consts::PI * hz) * 1e6;
            println!(
                "REPORT {name} channel {channel}: ours {ours_amp:.4}, ffmpeg {their_amp:.4} \
                 ({db:+.3} dB), time {us:+.2} µs"
            );
            assert!(
                (ours_amp - level).abs() < 0.005,
                "{name} {channel}: {ours_amp}"
            );
            assert!(db.abs() < 0.1, "{name} {channel}: {db} dB from ffmpeg");
            // Ours is in time with the signal that was encoded (a sine starting at
            // phase 0); ffmpeg's decoder leaves its filter's delay in (about 14 µs),
            // the same for every frequency, and the same polarity.
            let ours_us = ours_phase / (2.0 * std::f64::consts::PI * hz) * 1e6;
            assert!(
                ours_us.abs() < 1.0,
                "{name} {channel}: {ours_us} µs from the signal"
            );
            assert!(
                (5.0..25.0).contains(&us),
                "{name} {channel}: {us} µs from ffmpeg"
            );
            delays.push(us);
            // The other channel's tone is not in this one.
            let (leak, _) = measure(&theirs, 1 - channel, hz);
            assert!(
                leak < 1e-3,
                "{name}: ffmpeg sees channel {channel} elsewhere"
            );
        }
        // A plain delay: the same at 1 and at 5 kHz.
        assert!((delays[0] - delays[1]).abs() < 0.5, "{name}: {delays:?}");
    }
}

/// Writes DSD files for trying the app by hand: `ONEUM_DSD_OUT=<folder>`.
#[test]
#[ignore = "writes files for a manual check"]
fn write_dsd_files_for_a_manual_check() {
    use oneum::audio::dsd::encode::{Modulator, dff, dsf};
    let Some(dir) = std::env::var_os("ONEUM_DSD_OUT").map(PathBuf::from) else {
        return;
    };
    let rate = 2_822_400u32;
    let samples = u64::from(rate) * 20;
    let mut m = Modulator::new();
    for n in 0..samples {
        let t = n as f64 / f64::from(rate);
        m.push(0.3 * (2.0 * std::f64::consts::PI * 440.0 * t).sin());
    }
    let bits = m.finish();
    let half = (samples / 2 / 8) as usize;
    std::fs::write(
        dir.join("01 First.dsf"),
        dsf(
            rate,
            &[bits[..half].to_vec(), bits[..half].to_vec()],
            samples / 2,
            None,
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("02 Second.dff"),
        dff(rate, &[bits[half..].to_vec(), bits[half..].to_vec()], None),
    )
    .unwrap();
}

/// Playback hands the demuxer the stream after the ID3v2 tags in front (tags come from
/// the library): a file with a huge tag of tiny frames, several tags in a row, or a tag
/// with a footer plays the same samples and seeks to the same frames as without them.
#[test]
fn the_tags_in_front_of_an_mp3_are_looked_past() {
    let dir = tempfile::tempdir().unwrap();
    let plain = std::fs::read(fixture("gap_a.mp3")).unwrap();
    let syncsafe = |n: usize| {
        [
            (n >> 21) as u8 & 0x7F,
            (n >> 14) as u8 & 0x7F,
            (n >> 7) as u8 & 0x7F,
            n as u8 & 0x7F,
        ]
    };
    let tag = |frames: usize, footer: bool| {
        let body: Vec<u8> = (0..frames)
            .flat_map(|i| {
                let mut f = b"TXXX".to_vec();
                f.extend(syncsafe(6));
                f.extend([0, 0, 0, b'k', 0, b'0' + (i % 10) as u8, b'v', 0]);
                f
            })
            .collect();
        let mut t = b"ID3\x04\x00".to_vec();
        t.push(if footer { 0x10 } else { 0 });
        t.extend(syncsafe(body.len()));
        t.extend(&body);
        if footer {
            t.extend(b"3DI\x04\x00\x10");
            t.extend(syncsafe(body.len()));
        }
        t
    };
    let mut tagged = tag(200_000, false);
    tagged.extend(tag(3, true));
    tagged.extend(tag(1, false));
    tagged.extend(&plain);
    let path = dir.path().join("tagged.mp3");
    std::fs::write(&path, &tagged).unwrap();
    let decode = |p: &std::path::Path, seek: Option<u64>| {
        let mut d = TrackDecoder::open(p).unwrap();
        if let Some(frame) = seek {
            d.seek(frame).unwrap();
        }
        let mut all = Vec::new();
        let mut chunk = Vec::new();
        while d.next(&mut chunk).unwrap() {
            all.extend_from_slice(&chunk);
        }
        (d.info().total_frames, all)
    };
    let (_, _, reference) = decode_all("gap_a.mp3");
    let (frames, samples) = decode(&path, None);
    assert_eq!(samples, reference);
    assert_eq!(frames, decode(&fixture("gap_a.mp3"), None).0);
    assert_eq!(
        decode(&path, Some(20_000)).1,
        decode(&fixture("gap_a.mp3"), Some(20_000)).1
    );
}

/// An MP3 in a variable bit rate that does not say how long it is (no Xing header: some
/// encoders write none, and a file cut out of another or put together of several has
/// lost it) plays to its end and is gone about in, whatever it begins with. (Its reader
/// guesses the length from the size of the first frames. Where those are larger than
/// the ones that follow, as in a song that begins loud, the guess is too short, and the
/// song was cut off there: this one, of twelve seconds, after four.)
#[test]
fn an_mp3_that_does_not_say_how_long_it_is_plays_to_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = std::fs::read(fixture("gap_a.mp3")).unwrap();
    // The frames of the tone, at 192 kbit/s, without the tag and the frame in front
    // that says how many there are.
    let (mut loud, mut frames, mut at) = (Vec::new(), 0u64, 44);
    while fixture.len() >= at + 626 {
        let frame = &fixture[at..at + 626 + usize::from(fixture[at + 2] >> 1 & 1)];
        assert_eq!(frame[..2], [0xFF, 0xFB]);
        if at > 44 {
            loud.extend_from_slice(frame);
            frames += 1;
        }
        at += frame.len();
    }
    assert_eq!(frames, 40);
    // Silence at 32 kbit/s: nothing but heads.
    let mut quiet = [0u8; 104];
    quiet[..4].copy_from_slice(&[0xFF, 0xFB, 0x10, loud[3]]);
    let silence = quiet.repeat(400);

    let loud_first = [&loud[..], &silence, &loud].concat();
    let quiet_first = [&silence[..], &loud, &loud].concat();
    for (name, bytes) in [("loud.mp3", loud_first), ("quiet.mp3", quiet_first)] {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let total = 480 * 1_152;
        let whole = decode_path(&path);
        assert_eq!(whole.len() / 2, total, "{name}: plays whole");
        let end = &whole[(total - 30 * 1_152) * 2..];
        assert!(rms(end) > 0.1, "{name}: with the sound at its end");
        let info = TrackDecoder::open(&path).expect("opens").info().clone();
        assert_eq!(info.total_frames, Some(total as u64), "{name}: its length");
        let last = total - 40_000;
        for frame in [1_000, 100_000, 300_000, last, total - 1, total, total * 9] {
            let rest = decode_from(&path, frame as u64).expect("seeks");
            let frame = frame.min(total);
            assert_eq!(rest.len() / 2, total - frame, "{name}: from {frame}");
            assert!(
                max_abs_diff(&rest, &whole[frame * 2..]) < 1e-4,
                "{name}: from {frame}"
            );
        }
    }
}

/// Large real files, made by hand (`ONEUM_LARGE_DIR=<folder>`, see docs/TESTING.md):
/// they open, play, and a seek to near their end lands there, although the demuxer reads
/// far more than 128 MB without audio while it seeks.
#[test]
#[ignore = "needs large files made by hand"]
fn large_files_open_and_seek_to_their_end() {
    let Some(dir) = std::env::var_os("ONEUM_LARGE_DIR").map(PathBuf::from) else {
        return;
    };
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    for path in names {
        let started = Instant::now();
        let mut d = TrackDecoder::open(&path).expect("opens");
        let info = d.info().clone();
        let total = info.total_frames.expect("length known");
        let mut chunk = Vec::new();
        assert!(d.next(&mut chunk).unwrap(), "{path:?}: plays");
        let target = total - u64::from(info.sample_rate) * 5;
        d.seek(target).unwrap();
        let mut after = 0u64;
        while d.next(&mut chunk).unwrap() {
            after += (chunk.len() / info.channels) as u64;
        }
        let size = std::fs::metadata(&path).unwrap().len() / 1_048_576;
        println!(
            "REPORT {}: {size} MB, {total} frames, {after} frames after the seek, {:?}",
            path.file_name().unwrap().to_string_lossy(),
            started.elapsed()
        );
        assert!(
            after.abs_diff(total - target) < u64::from(info.sample_rate) / 10,
            "{path:?}"
        );
    }
}

/// The processor time this thread has had: what it did, and not how long it had to wait
/// for its turn on a machine that is busy with something else.
#[cfg(unix)]
fn work_done() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid place for the answer, which the call only writes to.
    let answer = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(answer, 0, "the thread's clock");
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// (Windows: the clock on the wall.)
#[cfg(not(unix))]
fn work_done() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// A file whose audio is followed by gigabytes of zeros (a sparse file here; a damaged
/// disk or copy in life): the music plays and the track ends where the audio does, in
/// well under a second, instead of the demuxer searching the zeros to the end (a 10 GB
/// file took 21 s before).
#[test]
fn audio_followed_by_gigabytes_of_zeros_ends_where_the_audio_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zeros.mp3");
    let file = std::fs::File::create(&path).unwrap();
    std::io::Write::write_all(&mut &file, &std::fs::read(fixture("gap_a.mp3")).unwrap()).unwrap();
    file.set_len(3 * 1024 * 1024 * 1024).unwrap();
    let before = work_done();
    let mut d = TrackDecoder::open(&path).unwrap();
    let mut all = Vec::new();
    let mut chunk = Vec::new();
    while d.next(&mut chunk).unwrap() {
        all.extend_from_slice(&chunk);
    }
    let work = work_done() - before;
    assert!(work < Duration::from_secs(2), "{work:?}");
    let (_, _, reference) = decode_all("gap_a.mp3");
    assert_eq!(all, reference);
}

/// An Ogg file with something behind its last page that is no page (a tag a program
/// hung on it, the zeros of a copy that went wrong): a place at the end of the stream
/// or past it is looked for there, since another stream may follow (a chained
/// file), and none is found. The file is as long as its stream, and ends there.
#[test]
fn what_follows_the_last_page_of_an_ogg_file_is_not_taken_for_another_stream() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["gap_a.ogg", "gap_a.opus"] {
        let (_, channels, reference) = decode_all(name);
        let frames = (reference.len() / channels) as u64;
        let good = std::fs::read(fixture(name)).unwrap();
        let tag = [b"TAG".to_vec(), vec![b' '; 125]].concat();
        for (what, behind) in [("zeros", vec![0u8; 4096]), ("a tag", tag)] {
            let path = dir.path().join(format!("behind_{name}"));
            std::fs::write(&path, [good.clone(), behind].concat()).unwrap();
            let info = TrackDecoder::open(&path).expect("opens").info().clone();
            assert_eq!(info.total_frames, Some(frames), "{name}, {what}");
            assert!(decode_path(&path) == reference, "{name}, {what}");
            for frame in [frames - 1_000, frames, frames + 1, frames + 100_000] {
                let rest = decode_from(&path, frame).expect("seeks");
                let left = frames.saturating_sub(frame) as usize * channels;
                assert_eq!(rest.len(), left, "{name}, {what}: from {frame}");
            }
        }
    }
}

/// A CD image and its CUE sheet, written into `dir`: 44.1 kHz stereo 16-bit, five
/// seconds of a sweep with noise (every frame different), three tracks starting at 0,
/// 1 s + 37 CD frames and 3 s + 5 CD frames. Returns (image, sheet, track starts in
/// sample frames).
fn write_image_and_sheet(dir: &std::path::Path, image_name: &str) -> (PathBuf, PathBuf, [u64; 3]) {
    let rate = 44_100u32;
    let frames = rate * 5;
    let mut data = Vec::with_capacity(frames as usize * 4);
    let mut x: u32 = 7;
    for n in 0..frames {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let t = f64::from(n) / f64::from(rate);
        let sweep = (std::f64::consts::TAU * (200.0 + 400.0 * t) * t).sin() * 0.4;
        let noise = (f64::from(x >> 16) / 65_536.0 - 0.5) * 0.1;
        let l = ((sweep + noise) * 32_000.0) as i16;
        let r = ((sweep * 0.5 - noise) * 32_000.0) as i16;
        data.extend_from_slice(&l.to_le_bytes());
        data.extend_from_slice(&r.to_le_bytes());
    }
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&data);
    let wav = dir.join("image.wav");
    std::fs::write(&wav, bytes).expect("write image");
    let image = if image_name == "image.wav" {
        wav
    } else {
        let flac = dir.join(image_name);
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&wav)
            .args(["-c:a", "flac"])
            .arg(&flac)
            .status()
            .is_ok_and(|s| s.success());
        assert!(made, "ffmpeg could not make the FLAC image");
        std::fs::remove_file(&wav).expect("remove wav");
        flac
    };
    // The sheet names the WAV it was ripped to, as sheets often do after conversion.
    let sheet = dir.join("image.cue");
    std::fs::write(
        &sheet,
        "PERFORMER \"Tester\"\nTITLE \"Image\"\nFILE \"image.wav\" WAVE\n\
         TRACK 01 AUDIO\n TITLE \"One\"\n INDEX 01 00:00:00\n\
         TRACK 02 AUDIO\n TITLE \"Two\"\n INDEX 00 00:01:20\n INDEX 01 00:01:37\n\
         TRACK 03 AUDIO\n TITLE \"Three\"\n INDEX 01 00:03:05\n",
    )
    .expect("write sheet");
    (image, sheet, [0, 44_100 + 37 * 588, 3 * 44_100 + 5 * 588])
}

fn decode_path(path: &std::path::Path) -> Vec<f32> {
    let mut dec = TrackDecoder::open(path).expect("opens");
    let (mut all, mut buf) = (Vec::new(), Vec::new());
    while dec.next(&mut buf).expect("decodes") {
        all.extend_from_slice(&buf);
    }
    all
}

/// The tracks of a CUE sheet are exactly their stretches of the image: decoded one
/// after another they are the image sample for sample, each its own length, and seeking
/// inside a track lands on the right frame. Through the player's feed (from the file and
/// from memory) they follow each other without a gap. For a WAV and a FLAC image.
#[test]
fn cue_sheet_tracks_are_their_stretches_of_the_image() {
    let has_ffmpeg = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    let mut images = vec!["image.wav"];
    if has_ffmpeg {
        images.push("image.flac");
    } else {
        eprintln!("note: the FLAC image is skipped: ffmpeg is not installed");
    }
    for image_name in images {
        let dir = tempfile::tempdir().expect("tempdir");
        let (image, sheet, starts) = write_image_and_sheet(dir.path(), image_name);
        let whole = decode_path(&image);
        let total = (whole.len() / 2) as u64;
        let tracks: Vec<PathBuf> = (1..=3)
            .map(|n| oneum::library::cue::track_path(&sheet, n))
            .collect();
        let mut joined = Vec::new();
        for (i, track) in tracks.iter().enumerate() {
            let pcm = decode_path(track);
            let end = starts.get(i + 1).copied().unwrap_or(total);
            assert_eq!(
                (pcm.len() / 2) as u64,
                end - starts[i],
                "{image_name} track {}: length",
                i + 1
            );
            let dec = TrackDecoder::open(track).expect("opens");
            assert_eq!(dec.info().total_frames, Some(end - starts[i]));
            joined.extend(pcm);
        }
        assert_eq!(joined, whole, "{image_name}: the tracks are the image");

        // A seek inside track 2 lands on its frame.
        let mut dec = TrackDecoder::open(&tracks[1]).expect("opens");
        dec.seek(10_000).expect("seeks");
        let mut buf = Vec::new();
        assert!(dec.next(&mut buf).expect("decodes"));
        let at = ((starts[1] + 10_000) * 2) as usize;
        assert_eq!(&buf[..8], &whole[at..at + 8], "{image_name}: seek");

        // Played as three tracks in a row: one continuous signal.
        let names: Vec<String> = tracks.iter().map(|t| t.display().to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        for played in [play(&names, 44_100), play_from_memory(&names, 44_100, 0)] {
            assert_eq!(played.frames() as u64, total, "{image_name}: played length");
            assert_eq!(played.underruns, 0);
            let starts_seen: Vec<u64> = played.started().iter().map(|s| s.0).collect();
            assert_eq!(starts_seen, [1, 2, 3], "{image_name}: every track started");
            // Past the fade-in at the very start, what was heard is the image.
            let heard = &played.pcm[FADE_GUARD * 2..];
            let image_pcm = &whole[FADE_GUARD * 2..];
            assert!(
                max_abs_diff(heard, image_pcm) < 1e-6,
                "{image_name}: the boundaries are seamless"
            );
        }
    }
}

/// A sheet can be for a file of any format the app plays. Cut at random places, the
/// tracks are always their stretches of the file: each exactly as long as the sheet
/// says, together as long as the file, and (the cut made by seeking) the same audio as
/// the file decoded in one go — sample for sample for the lossless formats, and within
/// what a decoder that starts in the middle differs by for the lossy ones.
#[test]
fn sheet_tracks_of_every_format_are_their_stretches_of_the_file() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut noise = 0x2545_F491_4F6C_DD1Du64;
    let mut roll = move |n: u64| {
        noise ^= noise << 13;
        noise ^= noise >> 7;
        noise ^= noise << 17;
        (noise >> 11) % n
    };
    for (name, lossless) in [
        ("gap_a.wav", true),
        ("gap_a.flac", true),
        ("gap_a.aiff", true),
        ("gap_a.alac.m4a", true),
        ("gap_a.mp3", false),
        ("gap_a.mp2", false),
        ("gap_a.ogg", false),
        ("gap_a.aac.m4a", false),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let extension = name.split_once('.').expect("extension").1;
        let image = dir.path().join(format!("image.{extension}"));
        std::fs::copy(fixtures.join(name), &image).expect("copy fixture");
        let whole = decode_path(&image);
        let (rate, channels) = {
            let dec = TrackDecoder::open(&image).expect("opens");
            (dec.info().sample_rate, dec.info().channels)
        };
        let total = (whole.len() / channels) as u64;
        // The file's length in CD frames (75 to the second), rounded down.
        let cd_frames = total * 75 / u64::from(rate);
        assert!(cd_frames > 8, "{name}: too short to cut");
        for round in 0..12 {
            // Two to four tracks, starting at random CD frames (the first not always at 0).
            let mut starts: Vec<u64> = (0..2 + roll(3)).map(|_| roll(cd_frames)).collect();
            starts.sort_unstable();
            starts.dedup();
            let sheet = dir.path().join("image.cue");
            let mut text = format!("FILE \"image.{extension}\" WAVE\n");
            for (i, start) in starts.iter().enumerate() {
                text.push_str(&format!(
                    "TRACK {:02} AUDIO\nINDEX 01 {:02}:{:02}:{:02}\n",
                    i + 1,
                    start / 75 / 60,
                    start / 75 % 60,
                    start % 75
                ));
            }
            std::fs::write(&sheet, text).expect("write sheet");
            let frame = |cd: u64| cd * u64::from(rate) / 75;
            for (i, start) in starts.iter().enumerate() {
                let track = oneum::library::cue::track_path(&sheet, i as u32 + 1);
                let (from, to) = (
                    frame(*start),
                    starts.get(i + 1).map_or(total, |next| frame(*next)),
                );
                let pcm = decode_path(&track);
                let context = format!("{name} round {round} track {} of {starts:?}", i + 1);
                assert_eq!(
                    (pcm.len() / channels) as u64,
                    to - from,
                    "{context}: length"
                );
                let dec = TrackDecoder::open(&track).expect("opens");
                assert_eq!(dec.info().total_frames, Some(to - from), "{context}");
                let expected = &whole[from as usize * channels..to as usize * channels];
                if lossless {
                    assert!(pcm == expected, "{context}: not the file's audio");
                } else {
                    // A lossy decoder that starts in the middle needs a moment.
                    let skip = (4_608 * channels).min(pcm.len());
                    let diff = max_abs_diff(&pcm[skip..], &expected[skip..]);
                    assert!(diff < 1e-3, "{context}: differs by {diff}");
                }
                // A seek to a random place in the track: the rest of the track from
                // there, and nothing of the next one.
                if to > from {
                    let at = roll(to - from);
                    let mut dec = TrackDecoder::open(&track).expect("opens");
                    dec.seek(at).expect("seeks");
                    let (mut rest, mut buf) = (Vec::new(), Vec::new());
                    while dec.next(&mut buf).expect("decodes") {
                        rest.extend_from_slice(&buf);
                    }
                    let expected = &expected[at as usize * channels..];
                    assert_eq!(
                        rest.len(),
                        expected.len(),
                        "{context}: length after a seek to {at}"
                    );
                    if lossless {
                        assert!(rest == expected, "{context}: after a seek to {at}");
                    } else {
                        let skip = (4_608 * channels).min(rest.len());
                        let diff = max_abs_diff(&rest[skip..], &expected[skip..]);
                        assert!(diff < 1e-3, "{context}: seek to {at} differs by {diff}");
                    }
                }
            }
        }
    }
}

/// The tracks of a sheet and the image itself, queued in any order (a track twice, the
/// image between its own tracks): what is heard is each of them in turn, whole and
/// without a gap, read from the file or from memory (where tracks of one image share
/// one copy of it).
#[test]
fn sheet_tracks_in_any_order_play_as_queued() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (image, sheet, _) = write_image_and_sheet(dir.path(), "image.wav");
    let mut paths: Vec<PathBuf> = (1..=3)
        .map(|n| oneum::library::cue::track_path(&sheet, n))
        .collect();
    paths.push(image);
    let audio: Vec<Vec<f32>> = paths.iter().map(|p| decode_path(p)).collect();
    let mut noise = 0x9E37_79B9_7F4A_7C15u64;
    let mut roll = move |n: u64| {
        noise ^= noise << 13;
        noise ^= noise >> 7;
        noise ^= noise << 17;
        (noise >> 11) % n
    };
    for round in 0..10 {
        let order: Vec<usize> = (0..2 + roll(5)).map(|_| roll(4) as usize).collect();
        let names: Vec<String> = order
            .iter()
            .map(|&i| paths[i].display().to_string())
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let expected: Vec<f32> = order
            .iter()
            .flat_map(|&i| audio[i].iter().copied())
            .collect();
        for (how, played) in [
            ("file", play(&names, 44_100)),
            ("memory", play_from_memory(&names, 44_100, 0)),
        ] {
            let context = format!("round {round} ({how}): {order:?}");
            assert_eq!(played.underruns, 0, "{context}");
            assert_eq!(played.frames() * 2, expected.len(), "{context}: length");
            assert_eq!(played.started().len(), order.len(), "{context}: starts");
            let heard = &played.pcm[FADE_GUARD * 2..];
            assert!(
                max_abs_diff(heard, &expected[FADE_GUARD * 2..]) < 1e-6,
                "{context}: not what was queued"
            );
        }
    }
}

/// Damage inside a sheet track is passed over like anywhere else (the FLAC reader drops
/// the broken frame and finds the next), and the track still ends exactly where the
/// next one starts: the tracks joined are the image as it decodes, hole included
/// (counting what was decoded would run on into the next track by the hole's length).
#[test]
fn a_damaged_packet_does_not_move_where_a_sheet_track_ends() {
    let has_ffmpeg = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_ffmpeg {
        eprintln!("skipped: ffmpeg is not installed");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let (image, sheet, starts) = write_image_and_sheet(dir.path(), "image.flac");
    // Damage a stretch in the middle of the first track (about 0.7 s into a 5 s image;
    // the first track runs to 1.4 s).
    let mut bytes = std::fs::read(&image).expect("read");
    let at = bytes.len() * 14 / 100;
    for b in &mut bytes[at..at + 64] {
        *b ^= 0x5A;
    }
    std::fs::write(&image, &bytes).expect("write");

    let mut whole_dec = TrackDecoder::open(&image).expect("opens");
    let (mut whole, mut buf) = (Vec::new(), Vec::new());
    while whole_dec.next(&mut buf).expect("decodes") {
        whole.extend_from_slice(&buf);
    }
    assert!(
        whole.len() < 5 * 44_100 * 2,
        "the damage must leave a hole ({} samples)",
        whole.len()
    );
    let mut joined = Vec::new();
    for n in 1..=3 {
        joined.extend(decode_path(&oneum::library::cue::track_path(&sheet, n)));
    }
    assert_eq!(joined.len(), whole.len(), "nothing twice, nothing left out");
    assert!(
        joined == whole,
        "the tracks joined are the image as it decodes"
    );
    // The second track starts at its own start, untouched by the hole before it.
    let second = decode_path(&oneum::library::cue::track_path(&sheet, 2));
    let clean_len = (starts[2] - starts[1]) as usize * 2;
    assert_eq!(second.len(), clean_len);
}

/// Like [`play`], with every track after the first mixed into the end of the one
/// before it over `crossfade_ms` (what the player asks for between songs that are not
/// of one album, with crossfade switched on).
fn play_crossfaded(names: &[&str], rate: u32, crossfade_ms: u32) -> Played {
    let (mut engine, mut renderer) = Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
    let queue: Vec<TrackRequest> = names
        .iter()
        .enumerate()
        .map(|(i, name)| TrackRequest {
            crossfade_ms: if i == 0 { 0 } else { crossfade_ms },
            ..request(i as u64 + 1, name)
        })
        .collect();
    let slot = NextSlot::new();
    slot.set(
        queue
            .get(1)
            .cloned()
            .map_or(NextTrack::End, NextTrack::Track),
    );
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

/// What a crossfade of `overlap` frames makes of the end of `a` and the beginning of
/// `b` (both stereo): the gains of equal power, as the feed has them.
fn crossfaded(a: &[f32], b: &[f32], overlap: usize) -> Vec<f32> {
    let head = a.len() - overlap * 2;
    let mut out = a[..head].to_vec();
    for i in 0..overlap {
        let turn = (i as f32 + 0.5) / overlap as f32 * std::f32::consts::FRAC_PI_2;
        for channel in 0..2 {
            out.push(b[i * 2 + channel] * turn.sin() + a[head + i * 2 + channel] * turn.cos());
        }
    }
    out.extend_from_slice(&b[overlap * 2..]);
    out
}

/// Crossfade: the end of a track is mixed with the beginning of the next one, sample
/// for sample what the two give, and the next track counts as begun where the mix
/// begins. Everything outside the mix is the files' own audio.
#[test]
fn a_crossfade_mixes_the_end_of_a_track_with_the_beginning_of_the_next() {
    let (_, _, a) = decode_all("gap_a.wav");
    let (_, _, b) = decode_all("gap_b.wav");
    // 200 ms at 44.1 kHz.
    let overlap = 8_820;
    let expected = crossfaded(&a, &b, overlap);
    let played = play_crossfaded(&["gap_a.wav", "gap_b.wav"], 44_100, 200);
    assert_eq!(played.underruns, 0);
    assert_eq!(
        played.frames(),
        88_200 - overlap,
        "shorter than the two by what they share"
    );
    assert_eq!(
        played.started(),
        vec![(1, 0), (2, (44_100 - overlap) as u64)],
        "the second track begins where the mix begins"
    );
    // (The mix of two full-scale signals may be turned down by the peak limiter: then
    // the comparison holds for all that lies outside its reach only.)
    let diff = max_abs_diff(&played.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]);
    if played.limited == 0 {
        assert!(diff < 1e-6, "differs from the mix of the two by {diff}");
    } else {
        let before = (44_100 - overlap - 4_410) * 2;
        assert_eq!(
            max_abs_diff(
                &played.pcm[FADE_GUARD * 2..before],
                &expected[FADE_GUARD * 2..before]
            ),
            0.0
        );
    }
    // Without a crossfade the same two are joined as they are (the request says 0).
    assert_eq!(play(&["gap_a.wav", "gap_b.wav"], 44_100).frames(), 88_200);
}

/// Only the end of a track is held back for the mix. In a track that is much longer
/// than the fade, the holding begins somewhere in its middle, which nothing is heard
/// of: every frame is the file's own up to the mix, and the mix is the two files'.
/// A feed that begins near the track's end (a seek) holds from its first frame.
#[test]
fn a_long_track_is_held_back_only_at_its_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let rate = 44_100u32;
    let noise = |seed: u32| -> Vec<i16> {
        let mut x = seed;
        (0..rate * 6)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((x >> 16) as i16) / 6
            })
            .collect()
    };
    let (path_a, path_b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    write_wav(&path_a, rate, &noise(1));
    write_wav(&path_b, rate, &noise(2));
    let (a, b) = (decode_path(&path_a), decode_path(&path_b));
    assert_eq!(a.len(), rate as usize * 6 * 2);
    // One second, of tracks of six: the holding begins three seconds before the end.
    let overlap = rate as usize;
    let expected = crossfaded(&a, &b, overlap);
    for start_ms in [0u64, 4_500] {
        let (mut engine, mut renderer) =
            Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
        let queue = vec![
            TrackRequest {
                path: path_a.clone(),
                ..request(1, "gap_a.wav")
            },
            TrackRequest {
                path: path_b.clone(),
                crossfade_ms: 1000,
                ..request(2, "gap_b.wav")
            },
        ];
        let slot = NextSlot::new();
        slot.set(NextTrack::Track(queue[1].clone()));
        engine
            .start_feed(queue[0].clone(), start_ms, slot.clone())
            .expect("feed starts");
        engine.set_playing(true);
        let played = pump(&mut engine, &mut renderer, &queue, &slot);
        assert_eq!(played.underruns, 0);
        assert_eq!(played.limited, 0);
        let skipped = (start_ms * u64::from(rate) / 1000) as usize;
        assert_eq!(
            played.frames(),
            expected.len() / 2 - skipped,
            "from {start_ms} ms"
        );
        let diff = max_abs_diff(
            &played.pcm[FADE_GUARD * 2..],
            &expected[(skipped + FADE_GUARD) * 2..],
        );
        assert!(diff < 1e-6, "from {start_ms} ms: differs by {diff}");
    }
}

/// Three tracks, each mixed into the one before it; and through the rate converter,
/// where each track gets a converter of its own at the mix.
#[test]
fn crossfades_follow_each_other_and_pass_the_rate_converter() {
    let played = play_crossfaded(&["gap_a.wav", "gap_b.wav", "gap_a.wav"], 44_100, 100);
    assert_eq!(played.underruns, 0);
    assert_eq!(played.frames(), 3 * 44_100 - 2 * 4_410);
    assert_eq!(
        played.started(),
        vec![(1, 0), (2, 44_100 - 4_410), (3, 2 * (44_100 - 4_410))]
    );

    let played = play_crossfaded(&["gap_a.wav", "gap_b.wav"], 48_000, 200);
    assert_eq!(played.underruns, 0);
    // Two seconds less a fifth, at 48 kHz, give or take what the converters round.
    let frames = played.frames() as i64;
    assert!((frames - 86_400).abs() < 64, "{frames} frames");
    let second = played.started()[1].1 as i64;
    assert!((second - 38_400).abs() < 64, "second track at {second}");
    assert!(rms(&played.left()) > 0.01, "there is sound");
}

/// The track that was to be mixed in cannot be opened: the track before it ends as it
/// does, all of it, not faded into nothing.
#[test]
fn a_track_whose_follower_cannot_be_opened_ends_as_it_does() {
    let (_, _, a) = decode_all("gap_a.wav");
    let played = play_crossfaded(&["gap_a.wav", "no_such_file.wav"], 44_100, 300);
    assert_eq!(played.frames(), 44_100);
    assert_eq!(
        max_abs_diff(&played.pcm[FADE_GUARD * 2..], &a[FADE_GUARD * 2..]),
        0.0
    );
    assert!(
        played
            .events
            .iter()
            .any(|event| matches!(event, EngineEvent::TrackFailed { .. })),
        "and the failure is told"
    );
}

/// A song that breaks off while the end of the song before it still fades out under
/// it (its server goes away in the middle of the file) ends as a song does that is as
/// short as what was read of it: its end, mixed with that fade like the rest of it,
/// and then what is left of the fade. (What the rate conversion still held of the
/// broken song once went out behind the fade: a piece of the new song after the old
/// one had faded to nothing. At another speed, what the pacer still held of it went
/// out in front of the rest of the fade as it was, with nothing of the old song
/// under it.)
#[test]
fn a_song_that_breaks_off_under_the_fade_of_the_one_before_ends_in_that_fade() {
    use net_support::{HttpServer, Reply, response};
    use oneum::audio::remote::RemoteFile;
    let dir = tempfile::tempdir().expect("tempdir");
    // The server sends the first three fifths of the file and closes the connection;
    // asked for the rest, it fails. (Not for the file's last bytes, which the reader
    // looks at for tags when it opens the file.)
    let body = std::fs::read(fixture("gap_b.flac")).expect("fixture");
    let sent = body.len() * 3 / 5;
    let server = HttpServer::start(move |request| {
        let from: usize = request
            .header("range")
            .and_then(|range| range.strip_prefix("bytes="))
            .and_then(|range| range.trim_end_matches('-').parse().ok())
            .unwrap_or(0);
        if from + 4096 >= body.len() {
            let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
            return Reply::Bytes(response(
                206,
                "Partial Content",
                &[("Content-Type", "audio/flac"), ("Content-Range", &range)],
                &body[from.min(body.len())..],
            ));
        }
        if from != 0 {
            return Reply::Bytes(response(500, "Internal Server Error", &[], b""));
        }
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/flac\r\n\
             Accept-Ranges: bytes\r\nContent-Range: bytes 0-{}/{}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len() - 1,
            body.len(),
            body.len()
        );
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(&body[..sent]);
        Reply::Bytes(bytes)
    });
    let url = server.url("/broken.flac");
    // What can be read of it before it breaks: read as the feed reads it.
    let file = RemoteFile::open(&url).expect("the server answers");
    let (mut decoder, _) = TrackDecoder::open_remote(file).expect("opens");
    let (mut read, mut block) = (Vec::new(), Vec::new());
    let broke = loop {
        match decoder.next(&mut block) {
            Ok(true) => read.extend_from_slice(&block),
            Ok(false) => break false,
            Err(_) => break true,
        }
    };
    assert!(broke, "the song breaks off: it does not end");
    let frames = read.len() / 2;
    assert!(
        frames > 4_410 && frames < 30_000,
        "{frames} frames were read of it"
    );
    // The same song, as short as that, in a file of its own (the fixture has the same
    // samples on both channels, as the files `write_wav` writes have).
    let samples: Vec<i16> = read
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| {
            assert_eq!(frame[0], frame[1]);
            (frame[0] * 32_768.0).round() as i16
        })
        .collect();
    let short = dir.path().join("short.wav");
    write_wav(&short, 44_100, &samples);
    assert!(decode_path(&short) == read, "the same samples");

    // Through the rate conversion, and at another speed. The fade (0.8 s) is longer
    // than what there is of the second song: the first is still fading when it breaks.
    for (out_rate, speed) in [(48_000u32, 1.0f32), (44_100, 1.25)] {
        let set_up = |engine: &mut Engine| engine.set_speed(speed);
        let ended = play_set_up(
            &[fixture("gap_a.wav"), short.clone()],
            out_rate,
            800,
            set_up,
        );
        assert!(ended.failures().is_empty(), "{:?}", ended.failures());
        let broken = play_set_up(
            &[fixture("gap_a.wav"), PathBuf::from(&url)],
            out_rate,
            800,
            set_up,
        );
        assert_eq!(
            broken.failures(),
            vec![(2, PlaybackErrorKind::FileUnreadable)],
            "the failure is told"
        );
        assert_eq!(broken.started(), ended.started());
        assert_eq!(
            broken.frames(),
            ended.frames(),
            "at {out_rate} Hz and {speed} times the speed"
        );
        let diff = max_abs_diff(&broken.pcm, &ended.pcm);
        assert!(
            diff == 0.0,
            "at {out_rate} Hz and {speed} times the speed: differs by {diff} from the \
             song that ends there"
        );
    }
}

/// Opus and WavPack against another decoder: files made here with ffmpeg from noise, a
/// sweep and speech-like bursts (so that every mode of Opus is used: the music coder,
/// the speech coder and both together) are decoded by this app and by ffmpeg. WavPack
/// must be the same sample for sample; Opus, which a decoder may round differently,
/// within a small part of full scale.
///
/// Run with: `cargo test --test audio_pipeline -- against_ffmpeg --ignored --nocapture`.
#[test]
#[ignore = "needs ffmpeg with libopus"]
fn opus_and_wavpack_decode_as_ffmpeg_decodes_them() {
    let dir = tempfile::tempdir().expect("temp dir");
    let at = |name: &str| dir.path().join(name);
    let ffmpeg = |args: &[&str]| {
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("ffmpeg runs");
        assert!(
            out.status.success(),
            "ffmpeg {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    // Twenty seconds: pink noise under a sweep, loud and quiet stretches.
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=color=pink:sample_rate=48000:duration=20:amplitude=0.3:seed=7",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.4*sin(2*PI*(200+900*t)*t)*(0.55+0.45*sin(2*PI*0.7*t)):s=48000:d=20",
        "-filter_complex",
        "[0][1]amix=inputs=2:normalize=0,aformat=channel_layouts=stereo",
        "-c:a",
        "pcm_s16le",
        "source48.wav",
    ]);
    ffmpeg(&[
        "-i",
        "source48.wav",
        "-ar",
        "44100",
        "-c:a",
        "pcm_s24le",
        "source44_24.wav",
    ]);
    let ours = |name: &str| -> (u32, usize, Vec<f32>) {
        let mut dec = TrackDecoder::open(&at(name)).expect("file opens");
        let info = dec.info().clone();
        let (mut all, mut buf) = (Vec::new(), Vec::new());
        while dec.next(&mut buf).expect("file decodes") {
            all.extend_from_slice(&buf);
        }
        assert_eq!(dec.skipped_packets(), 0, "{name}: nothing damaged");
        (info.sample_rate, info.channels, all)
    };
    let theirs = |args: &[&str]| -> Vec<f32> {
        let mut all = vec!["-i"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["-f", "f32le", "-c:a", "pcm_f32le", "-"]);
        ffmpeg(&all)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect()
    };

    for (name, encode) in [
        ("music_128k.opus", vec!["-c:a", "libopus", "-b:a", "128k"]),
        ("music_48k.opus", vec!["-c:a", "libopus", "-b:a", "48k"]),
        (
            "voice_16k.opus",
            vec![
                "-c:a",
                "libopus",
                "-b:a",
                "16k",
                "-application",
                "voip",
                "-ac",
                "1",
            ],
        ),
        (
            "voice_32k.opus",
            vec!["-c:a", "libopus", "-b:a", "32k", "-application", "voip"],
        ),
        (
            "short_frames.opus",
            vec!["-c:a", "libopus", "-b:a", "96k", "-frame_duration", "5"],
        ),
        (
            "long_frames.opus",
            vec!["-c:a", "libopus", "-b:a", "64k", "-frame_duration", "60"],
        ),
    ] {
        let mut args = vec!["-i", "source48.wav"];
        args.extend(encode);
        args.push(name);
        ffmpeg(&args);
        let (rate, channels, pcm) = ours(name);
        // The other decoder: libopus itself, as ffmpeg runs it.
        let out = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-c:a", "libopus", "-i", name])
            .args(["-f", "f32le", "-c:a", "pcm_f32le", "-"])
            .current_dir(dir.path())
            .output()
            .expect("ffmpeg runs");
        assert!(out.status.success());
        let reference: Vec<f32> = out
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(rate, 48_000, "{name}");
        assert_eq!(
            pcm.len(),
            reference.len(),
            "{name}: as many samples as ffmpeg gives"
        );
        assert_eq!(
            pcm.len() / channels,
            48_000 * 20,
            "{name}: twenty seconds exactly"
        );
        let worst = max_abs_diff(&pcm, &reference);
        let error = rms(&pcm
            .iter()
            .zip(&reference)
            .map(|(a, b)| a - b)
            .collect::<Vec<_>>());
        println!(
            "REPORT {name}: {channels} ch, {} frames, largest difference from libopus {worst:.6}, RMS of the difference {error:.7}",
            pcm.len() / channels
        );
        assert!(worst < 2e-3, "{name}: differs from libopus by {worst}");
        assert!(error < 1e-4, "{name}: RMS difference from libopus {error}");
    }

    for (name, source, encode) in [
        ("s16.wv", "source48.wav", vec!["-c:a", "wavpack"]),
        ("s24.wv", "source44_24.wav", vec!["-c:a", "wavpack"]),
        (
            "s16_high.wv",
            "source48.wav",
            vec!["-c:a", "wavpack", "-compression_level", "8"],
        ),
        (
            "mono.wv",
            "source48.wav",
            vec!["-ac", "1", "-c:a", "wavpack"],
        ),
        (
            "float.wv",
            "source48.wav",
            vec![
                "-af",
                "volume=0.5",
                "-sample_fmt",
                "fltp",
                "-c:a",
                "wavpack",
            ],
        ),
    ] {
        let mut args = vec!["-i", source];
        args.extend(encode);
        args.push(name);
        ffmpeg(&args);
        let (_, channels, pcm) = ours(name);
        let reference = theirs(&[name]);
        assert_eq!(
            pcm.len(),
            reference.len(),
            "{name}: as many samples as ffmpeg gives"
        );
        let worst = max_abs_diff(&pcm, &reference);
        println!(
            "REPORT {name}: {channels} ch, {} frames, largest difference from ffmpeg {worst}",
            pcm.len() / channels
        );
        assert_eq!(
            worst, 0.0,
            "{name} must be what ffmpeg decodes, sample for sample"
        );
        // And a place in the middle is found exactly.
        let mut dec = TrackDecoder::open(&at(name)).expect("opens");
        let frame = (pcm.len() / channels) as u64 * 2 / 3 + 12_345;
        dec.seek(frame).expect("seeks");
        let mut buf = Vec::new();
        assert!(dec.next(&mut buf).expect("decodes"));
        let from = frame as usize * channels;
        assert_eq!(buf[..], pcm[from..from + buf.len()], "{name}: after a seek");
    }
}

/// Monkey's Audio, with a file put together by hand of frames marked silent (see
/// scripts/gen-fixtures.sh: there is no encoder to make one of music with): the file
/// is read, its length is known, and a position is found in it.
#[test]
fn monkeys_audio_is_read_and_sought_in() {
    let mut dec = TrackDecoder::open(&fixture("silence.ape")).expect("opens");
    let info = dec.info().clone();
    assert_eq!(
        (info.codec.as_str(), info.sample_rate, info.channels),
        ("ape", 44_100, 2)
    );
    assert_eq!(info.total_frames, Some(183_456));
    let mut buf = Vec::new();
    let mut count = |dec: &mut TrackDecoder| {
        let mut frames = 0;
        while dec.next(&mut buf).expect("decodes") {
            assert!(buf.iter().all(|s| *s == 0.0), "silence");
            frames += buf.len() / 2;
        }
        frames
    };
    assert_eq!(count(&mut dec), 183_456, "every frame of the file");
    assert_eq!(dec.skipped_packets(), 0);
    for (frame, left) in [
        (100_000u64, 83_456),
        (0, 183_456),
        (183_455, 1),
        (73_728, 109_728),
    ] {
        dec.seek(frame).expect("seeks");
        assert_eq!(count(&mut dec), left, "from frame {frame}");
    }
    dec.seek(200_000).expect("seeks");
    assert_eq!(count(&mut dec), 0, "nothing past the end");
}

/// A frame of Monkey's Audio is longer than the buffer between the decoder and the
/// output: the file plays through all the same (it is given in pieces), at the rate
/// of the file and through the resampler.
#[test]
fn a_file_of_long_blocks_plays_through_the_feed() {
    for rate in [44_100u32, 48_000] {
        let played = play(&["silence.ape"], rate);
        assert_eq!(played.underruns, 0, "at {rate} Hz");
        let expected = 183_456u64 * u64::from(rate) / 44_100;
        assert!(
            (played.frames() as u64).abs_diff(expected) <= 2,
            "at {rate} Hz: {} frames for {expected}",
            played.frames()
        );
        assert_eq!(played.started(), vec![(1, 0)]);
    }
    // FLAC with the largest blocks the format has (65,535 frames, a second and a
    // half): through to the end, sample for sample.
    let played = play(&["tone_big_blocks.flac"], 44_100);
    assert_eq!(played.frames(), 132_300);
    let (_, _, whole) = decode_all("tone_big_blocks.flac");
    assert_eq!(
        max_abs_diff(&played.pcm[FADE_GUARD * 2..], &whole[FADE_GUARD * 2..]),
        0.0
    );
    // And after a WavPack song without a gap between them.
    let played = play(&["gap_a.wv", "silence.ape"], 44_100);
    assert_eq!(played.frames(), 44_100 + 183_456);
    assert_eq!(played.started(), vec![(1, 0), (2, 44_100)]);
}

/// How strongly `hz` is in a signal sampled at `rate` (the amplitude of that one
/// frequency).
fn level_at(signal: &[f32], hz: f32, rate: u32) -> f32 {
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (n, s) in signal.iter().enumerate() {
        let turn = std::f64::consts::TAU * f64::from(hz) * n as f64 / f64::from(rate);
        re += f64::from(*s) * turn.cos();
        im += f64::from(*s) * turn.sin();
    }
    (2.0 * (re * re + im * im).sqrt() / signal.len().max(1) as f64) as f32
}

/// At another speed two songs take that much less or more time, the second begins
/// where the first ends, and the tone they hold stays at its pitch. So it is with a
/// device that runs above the rate the pacer works at (the sound is brought up to
/// the device's rate after it).
#[test]
fn another_speed_changes_the_length_and_keeps_the_pitch() {
    for (rate, speed) in [
        (44_100u32, 1.5f32),
        (44_100, 0.5),
        (48_000, 2.0),
        (96_000, 1.25),
    ] {
        let (mut engine, mut renderer) =
            Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
        engine.set_speed(speed);
        let queue: Vec<TrackRequest> = ["gap_a.wav", "gap_b.wav"]
            .iter()
            .enumerate()
            .map(|(i, n)| request(i as u64 + 1, n))
            .collect();
        let slot = NextSlot::new();
        slot.set(NextTrack::Track(queue[1].clone()));
        engine
            .start_feed(queue[0].clone(), 0, slot.clone())
            .expect("feed starts");
        engine.set_playing(true);
        let played = pump(&mut engine, &mut renderer, &queue, &slot);
        let what = format!("{rate} Hz at {speed}");
        assert_eq!(played.underruns, 0, "{what}");
        // A second of song is this many frames of output.
        let second = (f64::from(rate) / f64::from(speed)) as usize;
        let slack = rate as usize / 20;
        let started = played.started();
        assert_eq!(started.len(), 2, "{what}");
        assert_eq!(started[0], (1, 0), "{what}");
        assert!(
            (started[1].1 as usize).abs_diff(second) < slack,
            "{what}: the second song begins at {} of {second}",
            started[1].1
        );
        assert!(
            played.frames().abs_diff(2 * second) < 2 * slack,
            "{what}: {} frames for {}",
            played.frames(),
            2 * second
        );
        // Each song by itself (where they meet, see the test below).
        let left = played.left();
        let boundary = started[1].1 as usize;
        for (song, part) in [&left[..boundary], &left[boundary..]].iter().enumerate() {
            let middle = &part[part.len() / 8..part.len() * 7 / 8];
            let there = level_at(middle, 441.0, rate);
            assert!(
                (there - AMP).abs() < 0.05,
                "{what}, song {song}: the tone's level is {there}"
            );
            let moved = level_at(middle, 441.0 * speed, rate);
            assert!(
                moved < 0.05,
                "{what}, song {song}: {moved} of the tone moved in pitch"
            );
        }
        assert!(
            left.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "{what}"
        );
    }
}

/// At another speed two songs that follow each other without a gap (a tone that goes
/// on from the one into the other) go on into each other: the sound does not fade out
/// at the end of the first and in at the beginning of the second, and nothing of the
/// first's end is lost. (The pacer goes on from song to song.)
#[test]
fn at_another_speed_songs_without_a_gap_go_on_into_each_other() {
    for (rate, speed) in [(44_100u32, 1.25f32), (48_000, 0.75), (96_000, 1.5)] {
        let (mut engine, mut renderer) =
            Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
        engine.set_speed(speed);
        let queue: Vec<TrackRequest> = ["gap_a.wav", "gap_b.wav"]
            .iter()
            .enumerate()
            .map(|(i, n)| request(i as u64 + 1, n))
            .collect();
        let slot = NextSlot::new();
        slot.set(NextTrack::Track(queue[1].clone()));
        engine
            .start_feed(queue[0].clone(), 0, slot.clone())
            .expect("feed starts");
        engine.set_playing(true);
        let played = pump(&mut engine, &mut renderer, &queue, &slot);
        let what = format!("{rate} Hz at {speed}");
        let left = played.left();
        let boundary = played.started()[1].1 as usize;
        // The level over windows of 5 ms, from 150 ms before the second song to 150
        // ms into it: as high as in the middle of a song.
        let window = rate as usize / 200;
        let span = rate as usize * 3 / 20;
        let rms =
            |part: &[f32]| (part.iter().map(|s| s * s).sum::<f32>() / part.len() as f32).sqrt();
        let lowest = (boundary - span..boundary + span)
            .step_by(window)
            .map(|at| rms(&left[at..at + window]))
            .fold(f32::INFINITY, f32::min);
        let steady = AMP / std::f32::consts::SQRT_2;
        assert!(
            lowest > steady * 0.8,
            "{what}: the level falls to {lowest} of {steady} where the songs meet"
        );
        // Two seconds of songs, all of them (within what the pacer itself takes or
        // adds at the ends of the feed, as in the test above).
        let second = f64::from(rate) / f64::from(speed);
        assert!(
            (played.frames() as f64 - 2.0 * second).abs() < f64::from(rate) / 10.0,
            "{what}: {} frames for {}",
            played.frames(),
            2.0 * second
        );
    }
}

/// Plays `names` at `rate` with the upsampling filter the listener chose.
fn play_filtered(names: &[&str], rate: u32, filter: oneum::audio::upsample::Filter) -> Played {
    let (mut engine, mut renderer) = Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
    engine.set_output_settings(OutputSettings {
        filter,
        ..OutputSettings::default()
    });
    let queue: Vec<TrackRequest> = names
        .iter()
        .enumerate()
        .map(|(i, n)| request(i as u64 + 1, n))
        .collect();
    let slot = NextSlot::new();
    slot.set(
        queue
            .get(1)
            .cloned()
            .map_or(NextTrack::End, NextTrack::Track),
    );
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

/// With another upsampling filter, two songs that are one tone cut in two come out
/// at a whole multiple of their rate exactly that many times as long, the second
/// where the first ends, and as one tone still. Where the rate is not a whole multiple
/// the filter does not come into it.
#[test]
fn a_chosen_upsampling_filter_raises_songs_without_a_gap() {
    use oneum::audio::upsample::Filter;
    let songs = ["gap_a.flac", "gap_b.flac"];
    for factor in [2u32, 4, 8] {
        let rate = 44_100 * factor;
        let usual = play_filtered(&songs, rate, Filter::Sharp);
        assert_eq!(usual.frames(), 88_200 * factor as usize);
        for filter in [Filter::Slow, Filter::Minimum] {
            let played = play_filtered(&songs, rate, filter);
            let what = format!("{filter:?} at {rate} Hz");
            assert_eq!(played.underruns, 0, "{what}");
            assert_eq!(played.frames(), 88_200 * factor as usize, "{what}");
            assert_eq!(
                played.started(),
                vec![(1, 0), (2, 44_100 * u64::from(factor))],
                "{what}"
            );
            // The tone is there at its level, and nothing happens where the two
            // songs meet: around that place the signal is as smooth as anywhere.
            let left = played.left();
            let usual_left = usual.left();
            let level = level_at(&left[rate as usize / 2..rate as usize * 3 / 2], 441.0, rate);
            let usual_level = level_at(
                &usual_left[rate as usize / 2..rate as usize * 3 / 2],
                441.0,
                rate,
            );
            assert!(
                (level / usual_level - 1.0).abs() < 1e-3,
                "{what}: {level} for {usual_level}"
            );
            let step = |from: usize, to: usize| {
                left[from..to]
                    .windows(2)
                    .map(|w| (w[1] - w[0]).abs())
                    .fold(0.0f32, f32::max)
            };
            let seam = 44_100 * factor as usize;
            let reach = 200 * factor as usize;
            let (at_seam, elsewhere) = (
                step(seam - reach, seam + reach),
                step(seam / 2 - reach, seam / 2 + reach),
            );
            assert!(
                at_seam <= elsewhere * 1.02,
                "{what}: {at_seam} at the seam, {elsewhere} elsewhere"
            );
            // The symmetric filter is in step with the usual conversion, sample for
            // sample (the tone lies far below where the two differ).
            if filter == Filter::Slow {
                let guard = FADE_GUARD * factor as usize * 2;
                let diff = max_abs_diff(
                    &played.pcm[guard..played.pcm.len() - guard],
                    &usual.pcm[guard..usual.pcm.len() - guard],
                );
                assert!(diff < 1e-4, "{what}: {diff}");
            }
        }
    }
    // 44.1 → 48 kHz is no whole multiple: converted as ever, whatever the filter.
    let usual = play_filtered(&songs, 48_000, Filter::Sharp);
    for filter in [Filter::Slow, Filter::Minimum] {
        assert_eq!(play_filtered(&songs, 48_000, filter).pcm, usual.pcm);
    }
    // And a song at the output's own rate is not touched by any of them.
    let (_, _, whole) = decode_all("gap_a.flac");
    let played = play_filtered(&["gap_a.flac"], 44_100, Filter::Minimum);
    assert_eq!(
        max_abs_diff(&played.pcm[FADE_GUARD * 2..], &whole[FADE_GUARD * 2..]),
        0.0
    );
}

/// Upsampling asks the device for the highest of eight, four and two times a song's
/// rate that it offers; a device that offers none is left as it is.
#[test]
fn upsampling_runs_the_device_at_the_highest_whole_multiple_it_offers() {
    let (mut engine, _renderer) = Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    engine.set_offline_rates(&[44_100, 48_000, 88_200, 96_000, 176_400, 192_000]);
    assert_eq!(
        engine.preferred_rate(Some(44_100)),
        None,
        "the device is left alone"
    );
    engine.set_output_settings(OutputSettings {
        upsample: true,
        ..OutputSettings::default()
    });
    assert_eq!(engine.preferred_rate(Some(44_100)), Some(176_400));
    assert_eq!(engine.preferred_rate(Some(48_000)), Some(192_000));
    assert_eq!(engine.preferred_rate(Some(88_200)), Some(176_400));
    assert_eq!(engine.preferred_rate(Some(96_000)), Some(192_000));
    assert_eq!(engine.preferred_rate(Some(192_000)), None);
    assert_eq!(engine.preferred_rate(None), None);
    assert_eq!(engine.preferred_rate(Some(22_050)), Some(176_400));
    // A device without a whole multiple is left alone, unless the song's own rate is
    // asked for as well.
    engine.set_offline_rates(&[44_100, 48_000]);
    assert_eq!(engine.preferred_rate(Some(44_100)), None);
    assert_eq!(engine.preferred_rate(Some(22_050)), Some(44_100));
    engine.set_output_settings(OutputSettings {
        upsample: true,
        match_sample_rate: true,
        ..OutputSettings::default()
    });
    assert_eq!(engine.preferred_rate(Some(44_100)), Some(44_100));
    assert_eq!(engine.preferred_rate(Some(96_000)), Some(48_000));
    // Following the song's rate alone asks for that rate, as before.
    engine.set_offline_rates(&[44_100, 48_000, 88_200, 176_400]);
    engine.set_output_settings(OutputSettings {
        match_sample_rate: true,
        ..OutputSettings::default()
    });
    assert_eq!(engine.preferred_rate(Some(44_100)), Some(44_100));
}

/// An output that does not tell which rates it can run at (an iPhone's: any rate may
/// be asked for, and what comes of it is seen afterwards) is asked for the whole
/// multiples of a song's rate from the highest down, and, where it runs at none of
/// them and the song's own rate is to be followed too, for that. What it would not
/// run at is remembered and not asked for again; of another output nothing is known.
/// (Once the highest multiple was all that was ever asked for: an output that did
/// not have it, which is any that is built into a phone, was left at its own rate,
/// the song's rate was never asked for, and the refused rate was asked for anew with
/// every stream that was opened.)
#[test]
fn an_output_that_does_not_tell_its_rates_is_asked_down_to_the_songs_own_rate() {
    let both = OutputSettings {
        upsample: true,
        match_sample_rate: true,
        ..OutputSettings::default()
    };
    // What is built into a phone: nothing above 48 kHz.
    let (mut engine, _renderer) = Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
    engine.set_offline_asked_output(Some(48_000));
    engine.set_output_settings(both);
    assert_eq!(
        engine.preferred_rate(Some(44_100)),
        Some(352_800),
        "nothing is known of it yet"
    );
    engine.open_output_for(Some(44_100)).expect("opens");
    assert_eq!(engine.offline_asked(), [352_800, 176_400, 88_200, 44_100]);
    assert_eq!(
        engine.preferred_rate(Some(44_100)),
        Some(44_100),
        "the song's own rate, which it runs at"
    );
    // The next song of that rate: nothing that was refused is asked for again.
    engine.open_output_for(Some(44_100)).expect("opens");
    assert_eq!(engine.offline_asked()[4..], [44_100]);
    // A song of the other family of rates: its multiples have not been asked for yet.
    engine.open_output_for(Some(48_000)).expect("opens");
    assert_eq!(
        engine.offline_asked()[5..],
        [384_000, 192_000, 96_000, 48_000]
    );
    // A song at 96 kHz: every rate that would do for it has been refused. The output
    // is left as it is, and asked for nothing.
    assert_eq!(engine.preferred_rate(Some(96_000)), None);
    engine.open_output_for(Some(96_000)).expect("opens");
    assert_eq!(engine.offline_asked().len(), 9);

    // Another output (a DAC that runs at up to 192 kHz): asked from the top again,
    // and run at the highest multiple it has.
    engine.set_offline_asked_output(Some(192_000));
    engine.open_output_for(Some(44_100)).expect("opens");
    assert_eq!(engine.offline_asked(), [352_800, 176_400]);
    assert_eq!(engine.preferred_rate(Some(44_100)), Some(176_400));
    assert_eq!(engine.preferred_rate(Some(48_000)), Some(384_000));
    engine.open_output_for(Some(48_000)).expect("opens");
    assert_eq!(engine.offline_asked()[2..], [384_000, 192_000]);

    // Upsampling alone: the song's own rate is not asked for when no multiple is had.
    let (mut engine, _renderer) = Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
    engine.set_offline_asked_output(Some(48_000));
    engine.set_output_settings(OutputSettings {
        upsample: true,
        ..OutputSettings::default()
    });
    engine.open_output_for(Some(44_100)).expect("opens");
    assert_eq!(engine.offline_asked(), [352_800, 176_400, 88_200]);
    assert_eq!(engine.preferred_rate(Some(44_100)), None);
    // Following the song's rate alone: that rate, once, also when it is refused (an
    // output that runs at 48 kHz and nothing else, as a wireless speaker does).
    let (mut engine, _renderer) = Engine::new_offline(48_000, 1.0, ReplayGainSettings::default());
    engine.set_offline_asked_output(Some(48_000));
    engine.set_output_settings(OutputSettings {
        match_sample_rate: true,
        ..OutputSettings::default()
    });
    for _ in 0..3 {
        engine.open_output_for(Some(96_000)).expect("opens");
    }
    assert_eq!(engine.offline_asked(), [96_000]);
    assert_eq!(engine.preferred_rate(Some(96_000)), None);
}

/// Room correction: everything that plays is filtered with the impulse response,
/// each channel with its own, nothing comes out late at the response's own rate, and
/// two songs that are one tone cut in two are still one tone. At another output rate
/// the response is converted.
#[test]
fn room_correction_filters_what_plays_and_adds_no_delay() {
    use oneum::audio::room::Impulse;
    // Left: half as loud. Right: three frames late, and the other way up.
    let impulse = Impulse::from_frames(
        "test room",
        44_100,
        &[0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0],
    )
    .expect("an impulse response");
    let play_with_room = |names: &[&str], rate: u32| {
        let (mut engine, mut renderer) =
            Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
        engine.set_room(Some(std::sync::Arc::new(impulse.clone())));
        let queue: Vec<TrackRequest> = names
            .iter()
            .enumerate()
            .map(|(i, n)| request(i as u64 + 1, n))
            .collect();
        let slot = NextSlot::new();
        slot.set(
            queue
                .get(1)
                .cloned()
                .map_or(NextTrack::End, NextTrack::Track),
        );
        engine
            .start_feed(queue[0].clone(), 0, slot.clone())
            .expect("feed starts");
        engine.set_playing(true);
        pump(&mut engine, &mut renderer, &queue, &slot)
    };
    let songs = ["gap_a.flac", "gap_b.flac"];
    let plain = play(&songs, 44_100);
    let filtered = play_with_room(&songs, 44_100);
    assert_eq!(filtered.underruns, 0);
    assert_eq!(filtered.frames(), plain.frames(), "no frame more or less");
    assert_eq!(filtered.started(), plain.started());
    let frames = plain.frames();
    for n in FADE_GUARD..frames - FADE_GUARD {
        let (left, right) = (filtered.pcm[n * 2], filtered.pcm[n * 2 + 1]);
        assert!(
            (left - plain.pcm[n * 2] * 0.5).abs() < 1e-6,
            "left at {n}: {left}"
        );
        assert!(
            (right + plain.pcm[(n - 3) * 2 + 1]).abs() < 1e-6,
            "right at {n}: {right}"
        );
    }
    // At twice the rate the response is converted: the same tone, half as loud on
    // the left as without the room. What stands for its first sample there begins
    // a few milliseconds into it (see `Impulse::at_rate`): the music comes out that
    // much later, all of it, and the songs begin that much later.
    let plain = play(&songs, 88_200);
    let filtered = play_with_room(&songs, 88_200);
    let late = filtered.frames() - plain.frames();
    assert!(late > 0 && late < 88_200 / 100, "{late} frames late");
    let shifted: Vec<(u64, u64)> = plain
        .started()
        .iter()
        .map(|(id, at)| (*id, at + late as u64))
        .collect();
    assert_eq!(filtered.started(), shifted);
    let middle = 44_100..132_300;
    let level = |played: &Played| level_at(&played.left()[middle.clone()], 441.0, 88_200);
    let ratio = level(&filtered) / level(&plain);
    assert!((ratio - 0.5).abs() < 0.005, "{ratio}");
}

/// A response whose peak lies late (made with linear phase, its peak in its middle):
/// the music comes out that much later, all of it (the end of the last song is not
/// cut off when the feed ends), and the songs begin that much later in what is
/// written, so that the position is that of what is heard.
#[test]
fn room_correction_that_delays_the_music_plays_all_of_it_in_its_place() {
    use oneum::audio::room::Impulse;
    let delay = 11_025usize; // a quarter of a second at 44.1 kHz
    let mut frames = vec![0.0f32; (delay + 1) * 2];
    frames[delay * 2] = 1.0;
    frames[delay * 2 + 1] = 1.0;
    let impulse = Impulse::from_frames("late room", 44_100, &frames).expect("a response");
    let (mut engine, mut renderer) =
        Engine::new_offline(44_100, 1.0, ReplayGainSettings::default());
    engine.set_room(Some(std::sync::Arc::new(impulse)));
    let queue: Vec<TrackRequest> = ["gap_a.flac", "gap_b.flac"]
        .iter()
        .enumerate()
        .map(|(i, n)| request(i as u64 + 1, n))
        .collect();
    let slot = NextSlot::new();
    slot.set(NextTrack::Track(queue[1].clone()));
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    let filtered = pump(&mut engine, &mut renderer, &queue, &slot);
    let plain = play(&["gap_a.flac", "gap_b.flac"], 44_100);
    assert_eq!(filtered.underruns, 0);
    assert_eq!(
        filtered.frames(),
        plain.frames() + delay,
        "the delayed end is there"
    );
    let shifted: Vec<(u64, u64)> = plain
        .started()
        .iter()
        .map(|(id, at)| (*id, at + delay as u64))
        .collect();
    assert_eq!(filtered.started(), shifted);
    // Every sample of the songs, a quarter of a second later, up to the very end.
    let frames = plain.frames();
    for n in FADE_GUARD..frames {
        assert!(
            (filtered.pcm[(n + delay) * 2] - plain.pcm[n * 2]).abs() < 1e-5,
            "at {n}"
        );
    }
}

// ----- virtual speakers ---------------------------------------------------------------------

/// Plays the files at `paths` one after the other with `setup` done to the engine
/// first, every one after the first mixed into the end of the one before it over
/// `crossfade_ms`.
fn play_set_up(
    paths: &[PathBuf],
    rate: u32,
    crossfade_ms: u32,
    setup: impl Fn(&mut Engine),
) -> Played {
    let (mut engine, mut renderer) = Engine::new_offline(rate, 1.0, ReplayGainSettings::default());
    setup(&mut engine);
    let queue: Vec<TrackRequest> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| TrackRequest {
            item_id: i as u64 + 1,
            track_id: i as i64 + 1,
            path: path.clone(),
            replaygain: ReplayGainTags::default(),
            crossfade_ms: if i == 0 { 0 } else { crossfade_ms },
        })
        .collect();
    let slot = NextSlot::new();
    slot.set(
        queue
            .get(1)
            .cloned()
            .map_or(NextTrack::End, NextTrack::Track),
    );
    engine
        .start_feed(queue[0].clone(), 0, slot.clone())
        .expect("feed starts");
    engine.set_playing(true);
    pump(&mut engine, &mut renderer, &queue, &slot)
}

/// What the virtual speakers make of a whole file, worked out apart from the engine.
fn through_speakers(path: &std::path::Path) -> Vec<f32> {
    let mut decoder = TrackDecoder::open(path).expect("opens");
    let info = decoder.info().clone();
    let mut speakers =
        oneum::audio::spatial::Renderer::new(info.sample_rate, info.channels, info.layout)
            .expect("speakers for these channels");
    let (mut out, mut piece) = (Vec::new(), Vec::new());
    while decoder.next(&mut piece).expect("decodes") {
        speakers.process(&piece, &mut out);
    }
    out
}

/// Files of one kind, one after the other through one set of speakers, and what the
/// speakers still give when the last frame has gone in: the sound to its end. Returns
/// it, and how many frames of it come after the last file's last frame.
fn through_speakers_to_the_end(paths: &[PathBuf]) -> (Vec<f32>, usize) {
    let mut speakers: Option<oneum::audio::spatial::Renderer> = None;
    let (mut out, mut piece) = (Vec::new(), Vec::new());
    for path in paths {
        let mut decoder = TrackDecoder::open(path).expect("opens");
        let info = decoder.info().clone();
        let speakers = speakers.get_or_insert_with(|| {
            oneum::audio::spatial::Renderer::new(info.sample_rate, info.channels, info.layout)
                .expect("speakers for these channels")
        });
        assert!(speakers.is_for(info.sample_rate, info.channels, info.layout));
        while decoder.next(&mut piece).expect("decodes") {
            speakers.process(&piece, &mut out);
        }
    }
    let mut speakers = speakers.expect("a file");
    let tail = speakers.tail_frames();
    speakers.finish(&mut out);
    (out, tail)
}

/// By how many decibels the virtual speakers of a stereo file at `rate` change a
/// steady tone of `hz` that is the same in both channels, worked out apart from the
/// engine: the tone through a renderer of its own, once it has settled.
fn speakers_change_what_is_in_the_middle_by(hz: f32, rate: u32) -> f32 {
    let frames = rate as usize;
    let tone: Vec<f32> = (0..frames)
        .map(|n| {
            let turn = std::f64::consts::TAU * f64::from(hz) * n as f64 / f64::from(rate);
            (0.5 * turn.sin()) as f32
        })
        .collect();
    let both: Vec<f32> = tone.iter().flat_map(|sample| [*sample, *sample]).collect();
    let mut speakers =
        oneum::audio::spatial::Renderer::new(rate, 2, None).expect("speakers for stereo");
    let mut out = Vec::new();
    speakers.process(&both, &mut out);
    let left: Vec<f32> = out
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect();
    let settled = frames / 2..frames;
    20.0 * (level_at(&left[settled.clone()], hz, rate) / level_at(&tone[settled], hz, rate)).log10()
}

/// Virtual speakers: what plays is the file through them, frame for frame; what is in
/// the middle stays there; a tone cut in two files is still one tone where they meet;
/// and with them there is no crossfeed.
#[test]
fn virtual_speakers_play_what_they_make_of_the_file_and_keep_songs_joined() {
    let songs = [fixture("gap_a.flac"), fixture("gap_b.flac")];
    let plain = play(&["gap_a.flac", "gap_b.flac"], 44_100);
    let heard = play_set_up(&songs, 44_100, 0, |engine| engine.set_spatial(true));
    assert_eq!(heard.underruns, 0);
    assert_eq!(
        heard.limited, 0,
        "what is in the middle gets no louder than it was"
    );
    // Every frame of the songs, and what the speakers still give of the last one's
    // end: the sound of a speaker arrives a couple of milliseconds after it was played.
    let (to_the_end, tail) = through_speakers_to_the_end(&songs);
    assert_eq!(
        tail, 352,
        "eight milliseconds of response at 44.1 kHz, less a frame"
    );
    assert_eq!(heard.frames(), plain.frames() + tail);
    assert_eq!(heard.started(), plain.started());
    // The whole of it is the two files through one set of speakers, to the end of
    // the sound.
    assert_eq!(to_the_end.len(), heard.pcm.len());
    assert!(max_abs_diff(&heard.pcm[FADE_GUARD * 2..], &to_the_end[FADE_GUARD * 2..]) < 1e-6);
    // The fixtures have the same tone on both channels: the same in both ears.
    assert!(
        heard
            .pcm
            .as_chunks::<2>()
            .0
            .iter()
            .all(|frame| frame[0] == frame[1])
    );
    // The first song is the file through the speakers.
    let first = through_speakers(&songs[0]);
    let boundary = plain.started()[1].1 as usize;
    assert_eq!(first.len(), boundary * 2);
    assert!(
        max_abs_diff(
            &heard.pcm[FADE_GUARD * 2..boundary * 2],
            &first[FADE_GUARD * 2..]
        ) < 1e-6
    );
    // The tone is 441 Hz at 44.1 kHz, a hundred frames a cycle: where the two files
    // meet it goes on as it was (speakers that began anew there would begin from
    // silence, and the first milliseconds of the second file would be another sound).
    let left = heard.left();
    for n in boundary - 2_000..boundary + 2_000 {
        assert!(
            (left[n] - left[n - 100]).abs() < 1e-4,
            "at {n}, {} frames from where the files meet",
            n as i64 - boundary as i64
        );
    }
    // A sound in the middle at 441 Hz: under what it was by what the speakers of a
    // stereo file turn such a tone down by (they turn everything down so far that a
    // sound in the middle gets no pitch louder than it was), and by nothing else on
    // the way.
    let settled = 20_000..boundary - 2_000;
    let change = 20.0
        * (level_at(&left[settled.clone()], 441.0, 44_100)
            / level_at(&plain.left()[settled], 441.0, 44_100))
        .log10();
    let by_the_speakers = speakers_change_what_is_in_the_middle_by(441.0, 44_100);
    assert!(
        by_the_speakers < 0.0 && (change - by_the_speakers).abs() < 0.01,
        "{change:.3} dB, {by_the_speakers:.3} dB by the speakers"
    );

    // With them there is no crossfeed, whatever it is set to.
    let with_crossfeed = play_set_up(&songs, 44_100, 0, |engine| {
        engine.set_spatial(true);
        engine.set_crossfeed(oneum::audio::Crossfeed::Strong);
    });
    assert_eq!(with_crossfeed.pcm, heard.pcm);

    // To a device at another rate: the speakers work at the file's rate, and what
    // they give is converted like any other sound.
    let converted = play_set_up(&songs, 48_000, 0, |engine| engine.set_spatial(true));
    let expected = ((plain.frames() + tail) as u64 * 48_000).div_ceil(44_100) as usize;
    assert!(
        converted.frames().abs_diff(expected) <= 1,
        "{} frames, {expected} expected",
        converted.frames()
    );
    let middle = 24_000..expected - 24_000;
    let level = level_at(&converted.left()[middle], 441.0, 48_000);
    let here = level_at(&left[20_000..boundary - 2_000], 441.0, 44_100);
    assert!((level / here - 1.0).abs() < 0.01, "{level} and {here}");

    // Songs that are mixed into each other: as many frames, and beginning where
    // they begin without the speakers.
    let mixed_plain = play_crossfaded(&["gap_a.flac", "gap_b.flac"], 44_100, 500);
    let mixed = play_set_up(&songs, 44_100, 500, |engine| engine.set_spatial(true));
    assert_eq!(mixed.frames(), mixed_plain.frames() + tail);
    assert_eq!(mixed.started(), mixed_plain.started());
    assert!(mixed.pcm.iter().all(|sample| sample.is_finite()));
}

/// A surround file through virtual speakers: every channel is heard from its side
/// (louder in the ear on that side), the centre the same in both ears, the low
/// frequency channel not at all; and what plays is the file through the speakers.
#[test]
fn virtual_speakers_play_every_channel_of_a_surround_file_from_its_side() {
    if !have_ffmpeg() {
        eprintln!("note: skipped, ffmpeg is not installed");
        return;
    }
    let dir = tempfile::tempdir().expect("temp dir");
    for (name, layout, channels, codec) in multichannel_formats() {
        let path = dir.path().join(name);
        write_multichannel(&path, layout, channels, codec);
        let heard = play_set_up(std::slice::from_ref(&path), 48_000, 0, |engine| {
            engine.set_spatial(true)
        });
        assert_eq!(heard.underruns, 0, "{name}");
        assert_eq!(heard.limited, 0, "{name}");
        let (expected, tail) = through_speakers_to_the_end(std::slice::from_ref(&path));
        assert_eq!(heard.frames(), 4 * 48_000 + tail, "{name}");
        assert_eq!(expected.len(), heard.pcm.len(), "{name}");
        assert!(
            max_abs_diff(&heard.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]) < 1e-6,
            "{name}"
        );
        // (Measured over the file's own frames, a whole number of the tones' periods.)
        let of_the_file = &heard.pcm[..4 * 48_000 * 2];
        for (index, tone) in CHANNEL_TONES[..channels].iter().enumerate() {
            let left = tone_amplitude(of_the_file, 2, 0, 48_000, *tone);
            let right = tone_amplitude(of_the_file, 2, 1, 48_000, *tone);
            let what = format!("{name}: channel {index}: {left:.4} left, {right:.4} right");
            match index {
                // The centre.
                2 => assert!((left - right).abs() < 1e-4 && left > 0.01, "{what}"),
                // The low frequency channel.
                3 => assert!(left < 0.002 && right < 0.002, "{what}"),
                // Left speakers have the even numbers, right ones the odd.
                i if i % 2 == 0 => assert!(left > right * 1.08 && right > 0.005, "{what}"),
                _ => assert!(right > left * 1.08 && left > 0.005, "{what}"),
            }
        }
    }
}

/// A stereo file of `frames` frames of silence at `rate` with one click in it, in
/// its last frame.
fn write_wav_that_ends_with_a_click(path: &std::path::Path, rate: u32, frames: usize) {
    let mut samples = vec![0i16; frames];
    *samples.last_mut().expect("a frame") = 16_000;
    write_wav(path, rate, &samples);
}

/// The end of the music comes out of the virtual speakers: the sound of a speaker
/// arrives a couple of milliseconds after it was played, and a feed does not end
/// before the last of it has. (The speakers gave a frame for a frame and were let go
/// with the last one: of a click in a file's last frame nothing was heard at all.)
#[test]
fn virtual_speakers_let_the_end_of_the_last_song_out() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("click.wav");
    write_wav_that_ends_with_a_click(&path, 48_000, 24_000);
    let songs = [path];
    let heard = play_set_up(&songs, 48_000, 0, |engine| engine.set_spatial(true));
    let (expected, tail) = through_speakers_to_the_end(&songs);
    assert_eq!(heard.frames(), 24_000 + tail);
    assert!(max_abs_diff(&heard.pcm, &expected) < 1e-6);
    // The click is there: as loud as a click through the front pair is.
    let loudest = heard.pcm.iter().fold(0.0f32, |most, s| most.max(s.abs()));
    assert!(loudest > 0.05, "the click was heard: {loudest}");
    // To a device at another rate the end goes through the conversion like the rest.
    let converted = play_set_up(&songs, 44_100, 0, |engine| engine.set_spatial(true));
    let loudest = converted
        .pcm
        .iter()
        .fold(0.0f32, |most, s| most.max(s.abs()));
    assert!(loudest > 0.05, "the click was heard: {loudest}");
    // At another speed the end goes through the pacer, and the feed ends as it does
    // without the speakers: as many frames (the pacer gives whole pieces) and no
    // break. (What is heard of a click in a file's very last frame at another speed
    // is not asked here: the pacer itself gives next to nothing of it, with the
    // speakers and without them, 0.0000013 of full scale for this file without.)
    let paced = play_set_up(&songs, 48_000, 0, |engine| {
        engine.set_spatial(true);
        engine.set_speed(1.25);
    });
    let plain_paced = play_set_up(&songs, 48_000, 0, |engine| engine.set_speed(1.25));
    assert_eq!(paced.underruns, 0);
    assert!(
        paced.frames() >= plain_paced.frames() && paced.frames() < plain_paced.frames() + 4_800,
        "{} frames, {} without the speakers",
        paced.frames(),
        plain_paced.frames()
    );
}

/// A song of another kind follows without a gap (one channel, then two, at one sample
/// rate): the speakers are made anew for it, and what the speakers of the song before
/// still give of its end lies under its beginning, frame for frame. Nothing of the
/// first song is missing and no frame is put in between. (It was dropped with the
/// speakers, and the second song began from silence: a hole of two milliseconds.)
#[test]
fn virtual_speakers_of_another_kind_take_over_with_nothing_missing() {
    let songs = [fixture("tone_mono.wav"), fixture("gap_a.wav")];
    let rate = {
        let (first, second) = (
            TrackDecoder::open(&songs[0]).expect("opens").info().clone(),
            TrackDecoder::open(&songs[1]).expect("opens").info().clone(),
        );
        assert_eq!((first.channels, second.channels), (1, 2));
        assert_eq!(first.sample_rate, second.sample_rate);
        first.sample_rate
    };
    let plain = play_set_up(&songs, rate, 0, |_| {});
    let heard = play_set_up(&songs, rate, 0, |engine| engine.set_spatial(true));
    assert_eq!(heard.underruns, 0);
    assert_eq!(
        heard.started(),
        plain.started(),
        "no frame between the songs"
    );
    // Each song through speakers of its own, the first one's end under the second.
    let (first, tail) = through_speakers_to_the_end(&songs[..1]);
    let (second, _) = through_speakers_to_the_end(&songs[1..]);
    let boundary = first.len() - tail * 2;
    assert_eq!(boundary, plain.started()[1].1 as usize * 2);
    let mut expected = first[..boundary].to_vec();
    expected.extend_from_slice(&second);
    for (sample, under) in expected[boundary..].iter_mut().zip(&first[boundary..]) {
        *sample += under;
    }
    assert_eq!(heard.pcm.len(), expected.len());
    assert!(max_abs_diff(&heard.pcm[FADE_GUARD * 2..], &expected[FADE_GUARD * 2..]) < 1e-6);
}

/// A song at another sample rate follows: what the speakers of the song before still
/// give of its end is played behind it (it cannot lie under a song at another rate),
/// and the next song begins after that.
#[test]
fn virtual_speakers_end_a_song_before_one_at_another_rate() {
    let dir = tempfile::tempdir().expect("temp dir");
    let click = dir.path().join("click.wav");
    write_wav_that_ends_with_a_click(&click, 44_100, 22_050);
    let songs = [click, fixture("tone_48k.wav")];
    let plain = play_set_up(&songs, 48_000, 0, |_| {});
    let heard = play_set_up(&songs, 48_000, 0, |engine| engine.set_spatial(true));
    assert_eq!(heard.underruns, 0);
    // The second song begins later than without the speakers by the end of the first
    // one's sound (352 frames at 44.1 kHz, at the device's rate).
    let (begins_plain, begins) = (plain.started()[1].1, heard.started()[1].1);
    let tail = (352u64 * 48_000).div_ceil(44_100);
    assert!(
        begins.abs_diff(begins_plain + tail) <= 2,
        "the second song at {begins}, at {begins_plain} without the speakers"
    );
    // The click of the first song's last frame is heard before it.
    let before = &heard.pcm[FADE_GUARD * 2..begins as usize * 2];
    let loudest = before.iter().fold(0.0f32, |most, s| most.max(s.abs()));
    assert!(loudest > 0.05, "the click was heard: {loudest}");
}
