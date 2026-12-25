//! Random files of every format that plays: of any length down to one frame, at any
//! rate, with any encoder settings a file may come with. Each is decoded once from its
//! beginning to its end, and that is then what everything else about it has to agree
//! with: the length its header, the library and the loudness measurement go by, a
//! second decoder's (ffmpeg's) samples, what is heard after going to a place, and the
//! parts a CUE sheet cuts it into, which together are the file and nothing else. At last
//! it is written to while it is played.
//!
//! The files are made with ffmpeg (DSD files here); without it the test is skipped.
#[path = "library_support.rs"]
mod support;

use oneum::audio::check::check_file;
use oneum::audio::decoder::TrackDecoder;
use oneum::audio::loudness::measure_file;
use oneum::model::CheckVerdict;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 8) % n.max(1)
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }
}

/// One way to make a file.
struct Kind {
    name: &'static str,
    extension: &'static str,
    /// For ffmpeg.
    encode: &'static [&'static str],
    channels: &'static [usize],
    rates: &'static [u32],
    /// Frames in a packet: lengths and places next to its borders are where things go
    /// wrong.
    packet: u64,
    /// The shortest file worth the name, in packets: of a few frames of MPEG audio
    /// nobody can tell that it is any (ffmpeg cannot).
    at_least: u64,
    /// How far a sample may be from ffmpeg's: 0 for what is lossless.
    from_ffmpeg: Option<f32>,
    /// How far a sample after a seek may be from the same sample played to from the
    /// beginning.
    after_seek: f32,
    /// The frames after a seek that may be further off.
    settling: usize,
    /// Whether places are kept to the frame. (Matroska keeps them in milliseconds.)
    to_the_frame: bool,
    /// Whether the file says how long it is.
    says_its_length: bool,
    /// Whether what it says is worked out from its size and its first packets: a packet
    /// or two too few or too many, and all of them are played.
    is_guessed: bool,
}

const fn kind(
    name: &'static str,
    extension: &'static str,
    encode: &'static [&'static str],
    channels: &'static [usize],
    rates: &'static [u32],
    packet: u64,
) -> Kind {
    Kind {
        name,
        extension,
        encode,
        channels,
        rates,
        packet,
        at_least: 0,
        from_ffmpeg: Some(0.0),
        after_seek: 0.0,
        settling: 0,
        to_the_frame: true,
        says_its_length: true,
        is_guessed: false,
    }
}

impl Kind {
    const fn lossy(mut self) -> Self {
        self.from_ffmpeg = Some(2e-3);
        self.after_seek = 1e-3;
        self
    }

    const fn at_least(mut self, packets: u64) -> Self {
        self.at_least = packets;
        self
    }

    /// Lossy, and ffmpeg's own decoder is not one to go by: what ffmpeg's encoder of
    /// Vorbis writes it reads in another way than the format's reference decoder, with
    /// which this one agrees.
    const fn vorbis(mut self) -> Self {
        self = self.lossy();
        self.from_ffmpeg = None;
        self
    }

    /// The decoder guesses each packet from what it has heard before, and comes close to
    /// where it would be only after some time: a quarter of a second at the low rates.
    const fn opus(mut self) -> Self {
        self.from_ffmpeg = Some(2e-3);
        self.after_seek = 0.1;
        self.settling = 12_000;
        self
    }

    /// IMA's steps are rounded in two ways, and ffmpeg's is not the decoder's.
    const fn ima(mut self) -> Self {
        self.from_ffmpeg = Some(4e-3);
        self
    }

    const fn guessed(mut self) -> Self {
        self.is_guessed = true;
        self
    }

    const fn in_pieces(mut self) -> Self {
        self.says_its_length = false;
        self
    }

    const fn in_matroska(mut self) -> Self {
        self.to_the_frame = false;
        self
    }

    fn is_opus(&self) -> bool {
        self.name.contains("Opus")
    }
}

const ANY: &[u32] = &[
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
    352_800, 384_000,
];
const MPEG: &[u32] = &[
    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000,
];
const USUAL: &[u32] = &[32_000, 44_100, 48_000];
const OPUS: &[u32] = &[48_000, 24_000, 16_000, 8_000];

#[rustfmt::skip]
const KINDS: &[Kind] = &[
    kind("WAV, 8 bits", "wav", &["-c:a", "pcm_u8"], &[1, 2, 6], ANY, 1152),
    kind("WAV, 16 bits", "wav", &["-c:a", "pcm_s16le"], &[1, 2, 3, 4, 6, 8], ANY, 1152),
    kind("WAV, 24 bits", "wav", &["-c:a", "pcm_s24le"], &[1, 2, 6, 8], ANY, 1152),
    kind("WAV, 32 bits", "wav", &["-c:a", "pcm_s32le"], &[1, 2], ANY, 1152),
    kind("WAV, float", "wav", &["-c:a", "pcm_f32le"], &[1, 2, 6], ANY, 1152),
    kind("WAV, double", "wav", &["-c:a", "pcm_f64le"], &[1, 2], ANY, 1152),
    kind("WAV, A-law", "wav", &["-c:a", "pcm_alaw"], &[1, 2], USUAL, 1152),
    kind("WAV, µ-law", "wav", &["-c:a", "pcm_mulaw"], &[1, 2], USUAL, 1152),
    kind("WAV, ADPCM of Microsoft", "wav", &["-c:a", "adpcm_ms"], &[1, 2], USUAL, 1012),
    kind("WAV, ADPCM of IMA", "wav", &["-c:a", "adpcm_ima_wav"], &[1, 2], USUAL, 1017).ima(),
    kind("AIFF, 8 bits", "aiff", &["-c:a", "pcm_s8"], &[1, 2], ANY, 1152),
    kind("AIFF, 16 bits", "aiff", &["-c:a", "pcm_s16be"], &[1, 2, 6], ANY, 1152),
    kind("AIFF, 24 bits", "aiff", &["-c:a", "pcm_s24be"], &[1, 2], ANY, 1152),
    kind("AIFF, 32 bits", "aiff", &["-c:a", "pcm_s32be"], &[1, 2], ANY, 1152),
    kind("AIFF-C, sowt", "aif", &["-c:a", "pcm_s16le", "-f", "aiff"], &[1, 2], ANY, 1152),
    kind("AIFF-C, float", "aif", &["-c:a", "pcm_f32be", "-f", "aiff"], &[1, 2], ANY, 1152),
    kind("AIFF-C, A-law", "aif", &["-c:a", "pcm_alaw", "-f", "aiff"], &[1, 2], ANY, 1152),
    kind("FLAC, 16 bits", "flac", &["-c:a", "flac", "-sample_fmt", "s16"], &[1, 2, 6, 8], ANY, 4608),
    kind("FLAC, 24 bits", "flac", &["-c:a", "flac", "-sample_fmt", "s32"], &[1, 2, 6], ANY, 4608),
    kind("FLAC, small frames", "flac",
        &["-c:a", "flac", "-frame_size", "192", "-compression_level", "0"], &[1, 2], ANY, 192),
    kind("FLAC, odd frames", "flac",
        &["-c:a", "flac", "-frame_size", "1237", "-ch_mode", "mid_side"], &[2], ANY, 1237),
    kind("ALAC, 16 bits", "m4a", &["-c:a", "alac", "-sample_fmt", "s16p"], &[1, 2, 6], ANY, 4096),
    kind("ALAC, 24 bits", "m4a", &["-c:a", "alac", "-sample_fmt", "s32p"], &[1, 2], ANY, 4096),
    kind("WavPack, 16 bits", "wv", &["-c:a", "wavpack", "-sample_fmt", "s16p"], &[1, 2], ANY, 22_050),
    kind("WavPack, 24 bits and more", "wv", &["-c:a", "wavpack", "-sample_fmt", "s32p"], &[1, 2], ANY, 22_050),
    kind("WavPack, small blocks", "wv",
        &["-c:a", "wavpack", "-sample_fmt", "fltp", "-frame_size", "5000"], &[1, 2], ANY, 5000),
    kind("FLAC in Matroska", "mka", &["-c:a", "flac"], &[1, 2], ANY, 4608).in_matroska(),
    kind("PCM in Matroska", "mka", &["-c:a", "pcm_s16le"], &[1, 2], ANY, 1152).in_matroska(),
    kind("MP3, constant rate", "mp3", &["-c:a", "libmp3lame", "-b:a", "128k"], &[1, 2], MPEG, 1152).lossy(),
    kind("MP3, variable rate", "mp3", &["-c:a", "libmp3lame", "-q:a", "3"], &[1, 2], MPEG, 1152).lossy(),
    kind("MP3, no reservoir", "mp3",
        &["-c:a", "libmp3lame", "-b:a", "192k", "-reservoir", "0"], &[1, 2], USUAL, 1152).lossy().at_least(8),
    kind("MP3, constant rate, no header", "mp3",
        &["-c:a", "libmp3lame", "-b:a", "128k", "-write_xing", "0"], &[1, 2], USUAL, 1152).lossy().at_least(8).guessed(),
    kind("MP3, variable rate, no header", "mp3",
        &["-c:a", "libmp3lame", "-q:a", "2", "-write_xing", "0"], &[1, 2], USUAL, 1152).lossy().at_least(8).guessed(),
    kind("MP2", "mp2", &["-c:a", "mp2", "-b:a", "160k"], &[1, 2], USUAL, 1152).lossy().at_least(8).guessed(),
    // (Without its noise: that comes out of the decoder's own dice.)
    kind("AAC", "m4a", &["-c:a", "aac", "-aac_pns", "0", "-b:a", "128k"], &[1, 2], USUAL, 1024).lossy(),
    kind("AAC in pieces", "m4a",
        &["-c:a", "aac", "-aac_pns", "0", "-b:a", "128k", "-movflags",
          "+frag_keyframe+empty_moov+default_base_moof", "-frag_duration", "200000"],
        &[1, 2], USUAL, 1024).lossy().in_pieces(),
    kind("Vorbis", "ogg", &["-c:a", "vorbis", "-strict", "-2", "-q:a", "5"], &[2], ANY, 1024).vorbis(),
    kind("Opus", "opus", &["-c:a", "libopus", "-b:a", "96k"], &[1, 2, 6, 8], OPUS, 960).opus(),
    kind("Opus, short packets", "opus",
        &["-c:a", "libopus", "-b:a", "128k", "-frame_duration", "2.5"], &[1, 2], OPUS, 120).opus(),
    kind("Opus, long packets", "opus",
        &["-c:a", "libopus", "-b:a", "64k", "-frame_duration", "60"], &[1, 2], OPUS, 2880).opus(),
    kind("DSF", "dsf", &[], &[1, 2], &[44_100], 4096),
    kind("DSDIFF", "dff", &[], &[1, 2], &[44_100], 4096),
];

/// Some tones of each channel's own under noise, interleaved.
fn music(noise: &mut Noise, frames: u64, channels: usize, rate: u32) -> Vec<f32> {
    let tones: Vec<(f64, f64, f64)> = (0..channels)
        .map(|_| {
            (
                60.0 + noise.below(900) as f64,
                300.0 + noise.below(u64::from(rate) / 5) as f64,
                0.02 + noise.below(100) as f64 / 1_000.0,
            )
        })
        .collect();
    let mut out = Vec::with_capacity(frames as usize * channels);
    for n in 0..frames {
        let turn = std::f64::consts::TAU * n as f64 / f64::from(rate);
        for (low, high, hiss) in &tones {
            let random = (noise.next() >> 32) as f64 / 2f64.powi(31) - 1.0;
            let tone = 0.3 * (turn * low).sin() + 0.12 * (turn * high).sin();
            out.push((tone + hiss * random) as f32);
        }
    }
    out
}

fn ffmpeg(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("ffmpeg runs");
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
    }
}

fn write_with_ffmpeg(
    path: &Path,
    kind: &Kind,
    pcm: &[f32],
    channels: usize,
    rate: u32,
) -> Result<(), String> {
    let raw = path.with_extension("raw");
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(&raw, bytes).expect("written");
    let layout = match channels {
        1 => "mono",
        2 => "stereo",
        3 => "2.1",
        4 => "quad",
        6 => "5.1",
        _ => "7.1",
    };
    let rate = rate.to_string();
    let mut args = vec!["-f", "f32le", "-ar", &rate, "-ch_layout", layout, "-i"];
    args.push(raw.to_str().expect("a plain name"));
    args.extend(kind.encode);
    args.push(path.to_str().expect("a plain name"));
    let made = ffmpeg(&args);
    std::fs::remove_file(&raw).expect("removed");
    made.map(|_| ())
}

/// The sound in one bit at 64 times the rate, in the container `extension` stands for.
fn write_dsd(path: &Path, extension: &str, pcm: &[f32], channels: usize, rate: u32) {
    let frames = pcm.len() / channels;
    let bytes: Vec<Vec<u8>> = (0..channels)
        .map(|channel| {
            let (mut first, mut second, mut last) = (0.0f32, 0.0f32, 0.0f32);
            let mut bytes = Vec::with_capacity(frames * 8);
            for frame in pcm.chunks_exact(channels) {
                for _ in 0..8 {
                    let byte = (0..8).fold(0u8, |byte, _| {
                        first += frame[channel] * 0.5 - last;
                        second += first - last;
                        last = if second >= 0.0 { 1.0 } else { -1.0 };
                        byte << 1 | u8::from(last > 0.0)
                    });
                    bytes.push(byte);
                }
            }
            bytes
        })
        .collect();
    let dsd_rate = rate * 64;
    let each = bytes[0].len();
    let mut out = Vec::new();
    if extension == "dsf" {
        let blocks = each.div_ceil(4096);
        let data = blocks * 4096 * channels;
        out.extend_from_slice(b"DSD ");
        out.extend_from_slice(&28u64.to_le_bytes());
        out.extend_from_slice(&(28 + 52 + 12 + data as u64).to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&52u64.to_le_bytes());
        for value in [1, 0, channels as u32, channels as u32, dsd_rate, 1] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&(each as u64 * 8).to_le_bytes());
        out.extend_from_slice(&4096u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(12 + data as u64).to_le_bytes());
        for block in 0..blocks {
            for channel in &bytes {
                let from = block * 4096;
                let piece = &channel[from..channel.len().min(from + 4096)];
                out.extend(piece.iter().map(|byte| byte.reverse_bits()));
                out.resize(out.len() + 4096 - piece.len(), 0);
            }
        }
    } else {
        let chunk = |name: &[u8; 4], data: &[u8]| {
            let mut chunk = name.to_vec();
            chunk.extend_from_slice(&(data.len() as u64).to_be_bytes());
            chunk.extend_from_slice(data);
            chunk.resize(chunk.len().next_multiple_of(2), 0);
            chunk
        };
        let mut names = (channels as u16).to_be_bytes().to_vec();
        let ids: [&[u8]; 2] = [b"SLFT", b"SRGT"];
        ids[..channels]
            .iter()
            .for_each(|id| names.extend_from_slice(id));
        let sound: Vec<u8> = (0..each)
            .flat_map(|at| bytes.iter().map(move |channel| channel[at]))
            .collect();
        let properties = [
            b"SND ".to_vec(),
            chunk(b"FS  ", &dsd_rate.to_be_bytes()),
            chunk(b"CHNL", &names),
            chunk(b"CMPR", b"DSD \x0Enot compressed\0"),
        ]
        .concat();
        let form = [
            b"DSD ".to_vec(),
            chunk(b"FVER", &0x0105_0000u32.to_be_bytes()),
            chunk(b"PROP", &properties),
            chunk(b"DSD ", &sound),
        ]
        .concat();
        out = chunk(b"FRM8", &form);
    }
    std::fs::write(path, out).expect("written");
}

/// Everything from where `decoder` is.
fn rest(decoder: &mut TrackDecoder) -> Result<Vec<f32>, String> {
    let (mut all, mut packet) = (Vec::new(), Vec::new());
    while decoder.next(&mut packet).map_err(|e| format!("{e:?}"))? {
        all.extend_from_slice(&packet);
    }
    Ok(all)
}

/// `path` from the frame `at` on, by a decoder of its own, as the player goes there.
fn from_place(path: &Path, at: u64) -> Result<Vec<f32>, String> {
    let mut decoder = TrackDecoder::open(path).map_err(|e| format!("{e:?}"))?;
    decoder.seek(at).map_err(|e| format!("{e:?}"))?;
    rest(&mut decoder)
}

/// What is wrong with `got`, if it should be `expected`.
fn difference(got: &[f32], expected: &[f32], channels: usize, limit: f32) -> Option<String> {
    if got.len() != expected.len() {
        return Some(format!(
            "{} frames, not {}",
            got.len() / channels,
            expected.len() / channels
        ));
    }
    let apart = |i: &usize| (got[*i] - expected[*i]).abs() > limit;
    let first = (0..got.len()).find(apart)?;
    let last = (0..got.len()).rev().find(apart)?;
    let most = got.iter().zip(expected).map(|(a, b)| (a - b).abs());
    Some(format!(
        "other samples in frames {}..={} of {}, by {} at most",
        first / channels,
        last / channels,
        got.len() / channels,
        most.fold(0.0, f32::max)
    ))
}

/// A length for a file of `kind`: near a border of its packets more often than not.
fn length(noise: &mut Noise, kind: &Kind, rate: u32) -> u64 {
    let (packet, rate) = (kind.packet, u64::from(rate));
    let frames = match noise.below(9) {
        0 => noise.below(3),
        1 => packet - 1 + noise.below(3),
        2 => 2 * packet - 1 + noise.below(3),
        3 => packet * (1 + noise.below(40)),
        4 => noise.below(packet),
        5 => rate / 50,
        _ => noise.below(2 * rate.min(100_000)),
    };
    // (A tag library divides by the length in milliseconds.)
    frames.max(rate / 1_000 + 1).max(kind.at_least * packet)
}

/// A file, decoded once.
struct Heard<'a> {
    path: &'a Path,
    kind: &'a Kind,
    whole: Vec<f32>,
    channels: usize,
    rate: u32,
}

impl Heard<'_> {
    fn frames(&self) -> u64 {
        (self.whole.len() / self.channels) as u64
    }

    fn part(&self, from: u64, to: u64) -> &[f32] {
        &self.whole[from as usize * self.channels..to as usize * self.channels]
    }

    /// What is wrong with `got`, played from a place that is `expected` when the file
    /// is played from its beginning.
    fn after_seek(&self, got: &[f32], expected: &[f32]) -> Option<String> {
        let mut expected = expected;
        let off = got.len().abs_diff(expected.len()) / self.channels;
        if !self.kind.to_the_frame && off as u32 <= self.rate / 1_000 + 1 {
            // A place that is found to the millisecond: the end is the file's all the
            // same, and up to there it is the same sound.
            let from = self.whole.len().checked_sub(got.len());
            expected = from.map_or(expected, |from| &self.whole[from..]);
        }
        let settled = self.kind.settling * self.channels;
        if got.len() == expected.len() && settled > 0 {
            let settled = settled.min(got.len());
            let (got, expected) = (&got[settled..], &expected[settled..]);
            return difference(got, expected, self.channels, self.kind.after_seek);
        }
        difference(got, expected, self.channels, self.kind.after_seek)
    }

    /// Goes to places all over the file, and past its end.
    fn go_to_places(&self, noise: &mut Noise, say: &mut impl FnMut(String)) {
        let (total, packet) = (self.frames(), self.kind.packet);
        for round in 0..12 {
            let border = noise.below(total / packet + 1) * packet;
            let at = match round {
                0 => 0,
                1 => 1,
                2 => total - 1,
                3 => total,
                // (A file that does not say where its end is was counted to there by the
                // library, and nobody is let past it.)
                4 if self.kind.says_its_length => total + 1 + noise.below(100_000),
                5 => border,
                6 => border.saturating_sub(1),
                7 => border + 1,
                8 => total.saturating_sub(packet + noise.below(2)),
                _ => noise.below(total),
            };
            let from = at.min(total);
            let wrong = match from_place(self.path, at) {
                Ok(got) => self.after_seek(&got, self.part(from, total)),
                Err(error) => Some(error),
            };
            if let Some(wrong) = wrong {
                say(format!("from frame {at} of {total}: {wrong}"));
            }
        }
    }

    /// Cuts the file up with a sheet: each part is its stretch of the file, from its
    /// beginning and from a place in it.
    fn cut_up(&self, noise: &mut Noise, say: &mut impl FnMut(String)) {
        let total = self.frames();
        let rate = u64::from(self.rate);
        // (Places in a sheet are in 75ths of a second.)
        let length = total * 75 / rate;
        let mut starts: Vec<u64> = (0..1 + noise.below(4))
            .map(|_| match noise.below(4) {
                0 => 0,
                1 => length.saturating_sub(noise.below(3)),
                _ => noise.below(length + 1),
            })
            .collect();
        starts.sort_unstable();
        starts.dedup();
        let name = self.path.file_name().expect("a file").to_string_lossy();
        let mut text = format!("FILE \"{name}\" WAVE\n");
        for (n, start) in starts.iter().enumerate() {
            let place = |at: u64| format!("{:02}:{:02}:{:02}", at / 4_500, at / 75 % 60, at % 75);
            text.push_str(&format!("TRACK {:02} AUDIO\n", n + 1));
            let gap = 1 + noise.below(20);
            if n > 0 && noise.below(2) == 0 && *start > starts[n - 1] + gap {
                text.push_str(&format!("INDEX 00 {}\n", place(start - gap)));
            }
            text.push_str(&format!("INDEX 01 {}\n", place(*start)));
        }
        let sheet = self.path.with_extension("cue");
        std::fs::write(&sheet, &text).expect("written");
        for (n, start) in starts.iter().enumerate() {
            let from = start * rate / 75;
            let to = starts.get(n + 1).map_or(total, |next| next * rate / 75);
            if to == total && self.kind.is_guessed {
                continue;
            }
            let track = oneum::library::cue::track_path(&sheet, n as u32 + 1);
            let into = noise.below(to - from + 1);
            let heard = TrackDecoder::open(&track)
                .map_err(|e| format!("{e:?}"))
                .and_then(|mut decoder| Ok((decoder.info().total_frames, rest(&mut decoder)?)));
            let may_not_know = to == total && !self.kind.says_its_length;
            let wrong = match heard {
                Err(error) => Some(error),
                Ok((said, _)) if said != Some(to - from) && !(said.is_none() && may_not_know) => {
                    Some(format!("says {said:?} frames"))
                }
                Ok((_, got)) => self.after_seek(&got, self.part(from, to)),
            };
            if let Some(wrong) = wrong {
                say(format!("the part {from}..{to} of {total}: {wrong}"));
            }
            let wrong = match from_place(&track, into) {
                Err(error) => Some(error),
                Ok(got) => self.after_seek(&got, self.part(from + into, to)),
            };
            if let Some(wrong) = wrong {
                say(format!(
                    "the part {from}..{to} of {total} from {into}: {wrong}"
                ));
            }
        }
        std::fs::remove_file(&sheet).expect("removed");
    }

    /// ffmpeg's samples of the same file.
    fn compare(&self, limit: f32, say: &mut impl FnMut(String)) {
        let mut args = Vec::new();
        if self.kind.is_opus() {
            // (Its own decoder of Opus is another one than the encoder's.)
            args.extend(["-c:a", "libopus"]);
        }
        args.extend(["-i", self.path.to_str().expect("a plain name")]);
        args.extend(["-f", "f32le", "-c:a", "pcm_f32le", "-"]);
        let theirs: Vec<f32> = match ffmpeg(&args) {
            Ok(bytes) => {
                let samples = bytes.as_chunks::<4>().0.iter();
                samples.map(|b| f32::from_le_bytes(*b)).collect()
            }
            // (See `at_least`: here the file says that it is an MP3, to who asks it.)
            Err(_) if self.kind.extension == "mp3" && self.frames() < 8 * self.kind.packet => {
                return;
            }
            Err(error) => return say(format!("ffmpeg does not decode it: {error}")),
        };
        // (It finds nothing in some FLAC files with very large packets that it wrote
        // itself. The format's own program reads them as this decoder does.)
        if theirs.is_empty() {
            return;
        }
        if let Some(wrong) = difference(&self.whole, &theirs, self.channels, limit) {
            say(format!("not as ffmpeg decodes it: {wrong}"));
        }
    }
}

/// Everything there is to say against one file.
fn listen(
    path: &Path,
    kind: &Kind,
    listed_ms: Option<u64>,
    noise: &mut Noise,
    say: &mut impl FnMut(String),
) {
    let mut decoder = match TrackDecoder::open(path) {
        Ok(decoder) => decoder,
        Err(error) => return say(format!("does not open: {error:?}")),
    };
    let info = decoder.info().clone();
    let whole = match rest(&mut decoder) {
        Ok(whole) if !whole.is_empty() => whole,
        other => return say(format!("does not play: {:?}", other.map(|_| "nothing"))),
    };
    if decoder.skipped_packets() > 0 {
        say(format!("{} packets skipped", decoder.skipped_packets()));
    }
    let heard = Heard {
        path,
        kind,
        whole,
        channels: info.channels,
        rate: info.sample_rate,
    };
    let frames = heard.frames();
    let length_is_right = match info.total_frames {
        Some(said) if kind.is_guessed => said.abs_diff(frames) <= 2 * kind.packet,
        Some(said) => said == frames || !kind.to_the_frame,
        None => !kind.says_its_length,
    };
    if !length_is_right {
        say(format!(
            "says {:?} frames, plays {frames}",
            info.total_frames
        ));
    }
    // (The tag library counts what an encoder of MP3s and AACs puts around the sound.)
    let rate = u64::from(info.sample_rate);
    let around = match kind.after_seek > 0.0 {
        true => 160.max(3 * kind.packet * 1_000 / rate),
        false => 1,
    };
    let ms = frames * 1_000 / rate;
    match listed_ms {
        Some(listed) if listed.abs_diff(ms) <= around => {}
        other => say(format!("listed with {other:?} ms, plays {ms}")),
    }
    let blocks = (frames / (rate / 10)).saturating_sub(3);
    match measure_file(path, &AtomicBool::new(false)) {
        Ok(Some(measured)) if measured.blocks.len() as u64 == blocks => {}
        Ok(Some(measured)) => say(format!(
            "measured in {} blocks, not {blocks}",
            measured.blocks.len()
        )),
        other => say(format!("not measured: {other:?}")),
    }
    let check = check_file(path, &AtomicBool::new(false));
    let verdict = check.map(|check| check.map(|check| check.verdict));
    if !matches!(
        verdict,
        Ok(Some(CheckVerdict::Verified | CheckVerdict::Decoded))
    ) {
        say(format!("the file check says {verdict:?}"));
    }
    if let Some(limit) = kind.from_ffmpeg.filter(|_| !kind.encode.is_empty()) {
        heard.compare(limit, say);
    }
    heard.go_to_places(noise, say);
    if kind.to_the_frame {
        heard.cut_up(noise, say);
    }
}

/// The file at `path` is written to while it is played: cut, emptied, filled with noise
/// or zeros, or moved along by a program that rewrites its tag in place. What is then
/// heard is of no matter, but it comes to an end, in numbers, and so does going to
/// another place afterwards.
fn changed_while_played(path: &Path, noise: &mut Noise, say: &mut impl FnMut(String)) {
    let Ok(mut decoder) = TrackDecoder::open(path) else {
        return; // (Told by `listen`.)
    };
    let bytes = std::fs::read(path).expect("the file");
    let info = decoder.info().clone();
    let frames = info.total_frames.unwrap_or(0);
    let mut packet = Vec::new();
    let mut heard = 0;
    let until = noise.below(frames) * info.channels as u64;
    while heard < until && decoder.next(&mut packet).unwrap_or(false) {
        heard += packet.len() as u64;
    }

    let at = noise.below(bytes.len() as u64) as usize;
    let by = 1 + noise.below(5_000) as usize;
    let mut random = |n: usize| (0..n).map(|_| noise.below(256) as u8).collect::<Vec<_>>();
    let (what, changed) = match random(1)[0] % 6 {
        0 => ("cut", bytes[..at].to_vec()),
        1 => ("emptied", Vec::new()),
        2 => ("noise", [&bytes[..at], &random(bytes.len() - at)].concat()),
        3 => ("grown", [&bytes[..], &random(100_000)].concat()),
        4 => {
            let (head, rest) = bytes.split_at(at.min(200));
            ("moved along", [head, &vec![0; by], rest].concat())
        }
        _ => ("moved up", bytes[by.min(bytes.len())..].to_vec()),
    };
    // (Into the same file, not beside it: the decoder has it open.)
    std::fs::write(path, changed).expect("written");

    // Half an hour at the lowest rate is far more than any of the files can hold.
    const ENDLESS: usize = 8_000 * 60 * 30;
    let mut to_the_end = |decoder: &mut TrackDecoder, after: &str| {
        let mut samples = 0;
        while decoder.next(&mut packet).unwrap_or(false) {
            samples += packet.len();
            if packet.iter().any(|sample| !sample.is_finite()) {
                return say(format!("{what} while played, {after}: not a number"));
            }
            if samples > ENDLESS {
                return say(format!("{what} while played, {after}: endless"));
            }
        }
    };
    to_the_end(&mut decoder, "played on");
    if decoder.seek(frames / 3).is_ok() {
        to_the_end(&mut decoder, "another place");
    }
}

/// More seeds for a longer search: ONEUM_MODEL_SEEDS=200 cargo test … every_format, and
/// ONEUM_FORMATS="FLAC,WavPack" for the kinds whose names begin so.
#[test]
fn every_format_plays_the_same_from_every_place() {
    if !support::ffmpeg_or_skip("every_format_plays_the_same_from_every_place") {
        return;
    }
    let number = |name: &str, usual: u64| {
        let set = std::env::var(name).ok();
        set.and_then(|n| n.parse().ok()).unwrap_or(usual)
    };
    let (first, seeds) = (
        number("ONEUM_FIRST_SEED", 1),
        number("ONEUM_MODEL_SEEDS", 1),
    );
    let only = std::env::var("ONEUM_FORMATS").unwrap_or_default();
    let mut problems = Vec::new();
    let mut files = 0;
    for seed in first..first + seeds {
        let env = support::TestEnv::new();
        let mut made: Vec<(PathBuf, &Kind, String, Noise)> = Vec::new();
        for (n, kind) in KINDS.iter().enumerate() {
            if !only.split(',').any(|only| kind.name.starts_with(only)) {
                continue;
            }
            // (Its own numbers for each kind: a file is the same without the others.)
            let own = seed.wrapping_mul(1_000).wrapping_add(n as u64);
            let mut noise = Noise(own.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let (channels, rate) = (noise.pick(kind.channels), noise.pick(kind.rates));
            let frames = length(&mut noise, kind, rate);
            let pcm = music(&mut noise, frames, channels, rate);
            let path = env.music().join(format!("{n}.{}", kind.extension));
            let what = format!(
                "seed {seed}, {}, {frames} frames at {rate} Hz, {channels} channels",
                kind.name
            );
            if kind.encode.is_empty() {
                write_dsd(&path, kind.extension, &pcm, channels, rate);
            } else if let Err(error) = write_with_ffmpeg(&path, kind, &pcm, channels, rate) {
                // (This ffmpeg lacks the encoder, or it does not take the rate.)
                eprintln!("note: {what} not made: {}", error.trim());
                let _ = std::fs::remove_file(&path);
                continue;
            }
            made.push((path, kind, what, noise));
        }
        let (library, _root) = env.open_scanned();
        let listed: HashMap<PathBuf, u64> = (library.snapshot().tracks.iter())
            .map(|track| {
                let path = track.path.canonicalize().expect("listed and there");
                (path, track.duration_ms)
            })
            .collect();
        for (path, kind, what, mut noise) in made {
            files += 1;
            let path = path.canonicalize().expect("still there");
            let listed_ms = listed.get(&path).copied();
            let mut say = |wrong| problems.push(format!("{what}: {wrong}"));
            listen(&path, kind, listed_ms, &mut noise, &mut say);
            changed_while_played(&path, &mut noise, &mut say);
        }
    }
    println!("{files} files");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
