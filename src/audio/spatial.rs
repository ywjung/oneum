//! Virtual speakers for headphones.
//!
//! Headphones give each ear one channel and nothing of the other. A speaker is heard
//! by both ears: the ear on the far side hears it a little later, quieter and duller
//! (the head is in the way), and the outer ear colours the sound by where it comes
//! from. Those differences are what tells a listener where a sound is. Here every
//! channel of a file is played by a speaker of its own that stands where the channel's
//! speaker stands in a room (left and right 30 degrees off the middle, the surrounds
//! at the sides and behind), the way a dummy head with microphones in its ears heard a
//! speaker there in a room without echoes: the channel is filtered once for each ear
//! with what was measured at that ear, and each ear gets the sum of all the speakers.
//!
//! What was measured is the SADIE II database's dummy head, in the form
//! `scripts/dev/make-hrir.py` brings it into (`assets/spatial` tells where it comes
//! from and all that is done to it). A speaker on the right is the one on the left
//! with the ears changed over, so that what is in the middle of the music stays in
//! the middle, to the sample.
//!
//! The tone: a dummy head hears a speaker in front with the colour of its own outer
//! ear, and what both front speakers play adds up in each ear at low frequencies. One
//! equalizer over all the responses (the same for every direction and both ears, so
//! that every difference between the ears and between the speakers stays what was
//! measured) makes the front pair leave the music's tone as it is: what is in the
//! middle of a stereo recording comes out as loud as it went in up to 1 kHz, and what
//! one speaker plays reaches the two ears together with the power it had from there
//! up. What two speakers do to a sound in the middle above 1 kHz stays: the two
//! arrive out of step at each ear, and around 1.6 kHz the sound is some decibels
//! weaker, as it is in front of two speakers in a room without echoes.
//!
//! The level: low notes reach both ears alike from every speaker, so the same low note
//! in every channel adds up in each ear. With more speakers than the front pair
//! everything is turned down by so much that this sum is what one channel was (the
//! plain mix of a surround file is turned down on the same ground).
//!
//! It stands where the channels of a file become two (`audio::feed`), at the file's own
//! rate, and takes the place of the plain mix there. It has no notion of the listener's
//! head turning, and none of a room.
use super::resample::StereoResampler;
use super::room::{Channel, Taps};
use rustfft::FftPlanner;
use std::sync::{Arc, Mutex, OnceLock};

/// What the dummy head's ears heard of a speaker in each direction that is used.
const MEASURED: &[u8] = include_bytes!("../../assets/spatial/sadie2-d1.hrir");
/// Frames of silence put around a response while it is converted to another rate.
const LEAD_FRAMES: usize = 256;
/// For how many rates the responses are kept ready (a queue of files is of one or
/// two; the ones before are made again when they come back).
const KEPT_RATES: usize = 4;
/// Where the front pair stands: so many degrees left and right of straight ahead.
const FRONT: u32 = 30;

/// One direction as it was measured: what the ear on the speaker's side heard, and the
/// ear on the far side.
struct Pair {
    /// Degrees off straight ahead (0) towards straight behind (180).
    azimuth: u32,
    near: Vec<f32>,
    far: Vec<f32>,
}

/// The directions as they were measured at one rate.
struct Set {
    rate: u32,
    pairs: Vec<Pair>,
}

/// Reads numbers off the front of the measured file.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl Reader<'_> {
    fn number(&mut self) -> Option<u32> {
        let (head, rest) = self.bytes.split_at_checked(4)?;
        self.bytes = rest;
        Some(u32::from_le_bytes(head.try_into().ok()?))
    }

    fn taps(&mut self, count: usize) -> Option<Vec<f32>> {
        let (head, rest) = self.bytes.split_at_checked(count.checked_mul(4)?)?;
        self.bytes = rest;
        let taps: Vec<f32> = head
            .as_chunks::<4>()
            .0
            .iter()
            .map(|four| f32::from_le_bytes(*four))
            .collect();
        taps.iter().all(|tap| tap.is_finite()).then_some(taps)
    }
}

/// The file `scripts/dev/make-hrir.py` writes (its format is described there).
fn read_sets(bytes: &[u8]) -> Option<Vec<Set>> {
    let mut reader = Reader {
        bytes: bytes.strip_prefix(b"ONEUMHR1")?,
    };
    let mut sets = Vec::new();
    for _ in 0..reader.number()? {
        let (rate, taps, directions) = (reader.number()?, reader.number()?, reader.number()?);
        if rate == 0 || taps == 0 {
            return None;
        }
        let mut pairs = Vec::new();
        for _ in 0..directions {
            pairs.push(Pair {
                azimuth: reader.number()?,
                near: reader.taps(taps as usize)?,
                far: reader.taps(taps as usize)?,
            });
        }
        sets.push(Set { rate, pairs });
    }
    reader.bytes.is_empty().then_some(sets)
}

fn measured() -> &'static [Set] {
    static SETS: OnceLock<Vec<Set>> = OnceLock::new();
    // (The file is part of the program, and a test reads it: it is what it should be.)
    SETS.get_or_init(|| read_sets(MEASURED).unwrap_or_default())
}

/// One direction made ready for audio at one rate.
struct ReadyPair {
    azimuth: u32,
    near: Arc<Taps>,
    /// The same as `near` (not a second one like it) straight ahead and behind.
    far: Arc<Taps>,
    /// What each lets through of the lowest notes (the sum of its taps).
    near_low: f32,
    far_low: f32,
}

/// The directions made ready for audio at one rate.
struct Ready {
    rate: u32,
    pairs: Vec<ReadyPair>,
    /// What an ear hears of the front pair when both speakers play the same (the
    /// two responses of a front speaker added), and what that lets through of the
    /// lowest notes.
    both: Arc<Taps>,
    both_low: f32,
}

/// A measured pair as it is used at `to`: converted where it was measured at another
/// rate (a filter keeps what it does when its samples are scaled by the ratio of the
/// rates). Both ears go through one conversion, and the silence it is given in front is
/// cut again to the frame: the time between the ears stays what it was.
fn at_rate(near: &[f32], far: &[f32], from: u32, to: u32) -> Option<(Vec<f32>, Vec<f32>)> {
    if from == to {
        return Some((near.to_vec(), far.to_vec()));
    }
    let silence = || std::iter::repeat_n(0.0, LEAD_FRAMES * 2);
    let frames: Vec<f32> = silence()
        .chain(near.iter().zip(far).flat_map(|(n, f)| [*n, *f]))
        .chain(silence())
        .collect();
    let mut out = Vec::new();
    let mut converter = StereoResampler::new(from, to).ok()?;
    converter.process(&frames, &mut out).ok()?;
    converter.flush(&mut out).ok()?;
    let ratio = f64::from(to) / f64::from(from);
    let cut = (LEAD_FRAMES as f64 * ratio).round() as usize;
    let length = ((near.len() as f64 * ratio).ceil() as usize).max(1);
    let scale = (1.0 / ratio) as f32;
    let kept = out.as_chunks::<2>().0.get(cut..)?;
    let kept = &kept[..length.min(kept.len())];
    Some((
        kept.iter().map(|pair| pair[0] * scale).collect(),
        kept.iter().map(|pair| pair[1] * scale).collect(),
    ))
}

/// The responses ready for audio at `rate`: as they were measured at that rate, or
/// made from the nearest rate above it that was measured (nothing is lost on the way
/// down), or from the highest one. Made once for a rate and kept.
fn ready(rate: u32) -> Option<Arc<Ready>> {
    static KEPT: Mutex<Vec<Arc<Ready>>> = Mutex::new(Vec::new());
    if rate == 0 {
        return None;
    }
    let mut kept = KEPT.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(found) = kept.iter().find(|ready| ready.rate == rate) {
        return Some(Arc::clone(found));
    }
    let sets = measured();
    let from = sets
        .iter()
        .filter(|set| set.rate >= rate)
        .min_by_key(|set| set.rate)
        .or_else(|| sets.iter().max_by_key(|set| set.rate))?;
    let mut planner = FftPlanner::<f32>::new();
    let mut pairs = Vec::with_capacity(from.pairs.len());
    let mut both = None;
    for pair in &from.pairs {
        let (near, far) = at_rate(&pair.near, &pair.far, from.rate, rate)?;
        if pair.azimuth == FRONT {
            let sum: Vec<f32> = near.iter().zip(&far).map(|(n, f)| n + f).collect();
            both = Some((Arc::new(Taps::new(&sum, &mut planner)), sum.iter().sum()));
        }
        let near_taps = Arc::new(Taps::new(&near, &mut planner));
        let far_taps = match near == far {
            true => Arc::clone(&near_taps),
            false => Arc::new(Taps::new(&far, &mut planner)),
        };
        pairs.push(ReadyPair {
            azimuth: pair.azimuth,
            near: near_taps,
            far: far_taps,
            near_low: near.iter().sum(),
            far_low: far.iter().sum(),
        });
    }
    let (both, both_low) = both?;
    let ready = Arc::new(Ready {
        rate,
        pairs,
        both,
        both_low,
    });
    if kept.len() >= KEPT_RATES {
        kept.remove(0);
    }
    kept.push(Arc::clone(&ready));
    Some(ready)
}

/// Where the speaker of a channel stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Nowhere: the low frequency channel is left out, as the plain mix leaves it out.
    Out,
    /// Both speakers of the front pair: a file of one channel is played by both, as
    /// a stereo set plays it (and as the same sound in both channels of a stereo
    /// file is played here).
    Both,
    /// In the middle: ahead (0) or behind (180).
    Middle(u32),
    /// So many degrees off straight ahead, to the left or to the right.
    Left(u32),
    Right(u32),
}

/// Where the speakers of a file's channels stand, in the order of the channels: by the
/// positions the file names (`layout`: Symphonia's bits, one for each channel), or by
/// the number of channels where it names none that are known. `None`: a number of
/// channels no arrangement is known for (the plain mix then does what it can).
fn places(channels: usize, layout: Option<u32>) -> Option<Vec<Place>> {
    // (Three channels or more are never low frequency channels alone: there are two
    // such positions.)
    layout
        .filter(|bits| channels > 2 && bits.count_ones() as usize == channels)
        .and_then(places_of_bits)
        .or_else(|| places_of_count(channels))
}

fn places_of_bits(bits: u32) -> Option<Vec<Place>> {
    use Place::{Left, Middle, Out, Right};
    let has = |bit: u32| bits & (1 << bit) != 0;
    // A file with speakers at the sides and behind has them at 90 and at 135 degrees.
    // With one pair for the surround, that pair stands at 110 degrees whichever of
    // the two it is called (5.1 is written both ways).
    let (rear, side) = match (has(4) || has(5), has(9) || has(10)) {
        (true, true) => (135, 90),
        _ => (110, 110),
    };
    // Speakers above and below the ears stand at the level of the ears here, where
    // they would stand seen from above (only that level was taken of what was
    // measured); the wide ones, which stand between the front and the sides, at the
    // sides.
    (0..32)
        .filter(|bit| has(*bit))
        .map(|bit| {
            Some(match bit {
                0 | 12 | 22 => Left(FRONT),
                1 | 14 | 23 => Right(FRONT),
                2 | 11 | 13 | 21 => Middle(0),
                3 | 18 => Out,
                4 | 15 => Left(rear),
                5 | 17 => Right(rear),
                6 => Left(15),
                7 => Right(15),
                8 | 16 => Middle(180),
                9 | 19 => Left(side),
                10 | 20 => Right(side),
                24 => Left(90),
                25 => Right(90),
                _ => return None,
            })
        })
        .collect()
}

/// By the number of channels alone, in the order the plain mix takes them to be in
/// (`dsp::to_stereo`: FL FR FC LFE and the surrounds). A file that names the same
/// positions gets the same places from `places_of_bits`: one surround pair stands at
/// 110 degrees here too (the pair of 6.1 as well, which has one speaker behind it).
fn places_of_count(channels: usize) -> Option<Vec<Place>> {
    use Place::{Left, Middle, Out, Right};
    let (l, r, c) = (Left(FRONT), Right(FRONT), Middle(0));
    Some(match channels {
        1 => vec![Place::Both],
        2 => vec![l, r],
        3 => vec![l, r, c],
        4 => vec![l, r, Left(110), Right(110)],
        5 => vec![l, r, c, Left(110), Right(110)],
        6 => vec![l, r, c, Out, Left(110), Right(110)],
        7 => vec![l, r, c, Out, Middle(180), Left(110), Right(110)],
        8 => vec![l, r, c, Out, Left(135), Right(135), Left(90), Right(90)],
        _ => return None,
    })
}

/// How many virtual speakers play a file of these channels (`None`: none do, the
/// plain mix is used).
pub fn speakers(channels: usize, layout: Option<u32>) -> Option<usize> {
    let places = places(channels, layout)?;
    Some(
        places
            .iter()
            .map(|place| match place {
                Place::Out => 0,
                Place::Both => 2,
                _ => 1,
            })
            .sum(),
    )
}

/// One channel's speaker at work.
enum Speaker {
    Out,
    /// In the middle: both ears hear the same.
    Middle(Channel),
    Side {
        to_left: Channel,
        to_right: Channel,
    },
}

/// Plays the channels of a file through virtual speakers: interleaved audio of the
/// file's channels in, interleaved stereo for headphones out.
pub struct Renderer {
    rate: u32,
    channels: usize,
    /// Where the speakers stand, one for each channel: what a file is told by. (The
    /// positions a file names are not: several ways of naming them, and naming none,
    /// come to the same speakers.)
    places: Vec<Place>,
    /// One for each channel, in the order of the channels.
    speakers: Vec<Speaker>,
    /// What brings the lowest notes back to what they were where every speaker plays
    /// the same (see the top of this file).
    gain: f32,
    one: Vec<f32>,
    other: Vec<f32>,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl Renderer {
    /// For a file of `channels` channels at `rate`. `None`: no arrangement of
    /// speakers is known for these channels, or the responses cannot be made for
    /// this rate.
    pub fn new(rate: u32, channels: usize, layout: Option<u32>) -> Option<Self> {
        let places = places(channels, layout)?;
        let ready = ready(rate)?;
        let pair = |azimuth: u32| ready.pairs.iter().find(|pair| pair.azimuth == azimuth);
        let (mut low_left, mut low_right) = (0.0f32, 0.0f32);
        let mut speakers = Vec::with_capacity(places.len());
        for place in &places {
            speakers.push(match *place {
                Place::Out => Speaker::Out,
                Place::Both => {
                    low_left += ready.both_low;
                    low_right += ready.both_low;
                    Speaker::Middle(Channel::new(&ready.both))
                }
                Place::Middle(azimuth) => {
                    let pair = pair(azimuth)?;
                    low_left += pair.near_low;
                    low_right += pair.near_low;
                    Speaker::Middle(Channel::new(&pair.near))
                }
                Place::Left(azimuth) => {
                    let pair = pair(azimuth)?;
                    low_left += pair.near_low;
                    low_right += pair.far_low;
                    Speaker::Side {
                        to_left: Channel::new(&pair.near),
                        to_right: Channel::new(&pair.far),
                    }
                }
                Place::Right(azimuth) => {
                    let pair = pair(azimuth)?;
                    low_left += pair.far_low;
                    low_right += pair.near_low;
                    Speaker::Side {
                        to_left: Channel::new(&pair.far),
                        to_right: Channel::new(&pair.near),
                    }
                }
            });
        }
        let most = low_left.max(low_right);
        if !most.is_finite() || most <= 0.0 {
            return None;
        }
        Some(Renderer {
            rate,
            channels,
            places,
            speakers,
            gain: 1.0 / most,
            one: Vec::new(),
            other: Vec::new(),
            left: Vec::new(),
            right: Vec::new(),
        })
    }

    /// Whether this one is for such a file: the next song then goes on in it, and
    /// what the speakers were still giving of the song before is heard under its
    /// beginning, as it is where one song runs into the next. It is for a file at
    /// its rate whose speakers stand where its own do, whatever the file calls them
    /// (a stereo file that names its two positions and one that names none are one
    /// kind, and so are the ways 5.1 is written).
    pub fn is_for(&self, rate: u32, channels: usize, layout: Option<u32>) -> bool {
        self.rate == rate && places(channels, layout).as_ref() == Some(&self.places)
    }

    /// Takes interleaved audio of the file's channels and appends what the two ears
    /// hear to `dst`, interleaved. Nothing is held back: as many frames come out as
    /// went in.
    pub fn process(&mut self, src: &[f32], dst: &mut Vec<f32>) {
        let frames = src.len() / self.channels.max(1);
        self.left.clear();
        self.left.resize(frames, 0.0);
        self.right.clear();
        self.right.resize(frames, 0.0);
        let add = |sum: &mut [f32], part: &[f32]| {
            for (sum, part) in sum.iter_mut().zip(part) {
                *sum += part;
            }
        };
        for (n, speaker) in self.speakers.iter_mut().enumerate() {
            if matches!(speaker, Speaker::Out) {
                continue;
            }
            // (What is no number would stay in a filter for as long as it is.)
            self.one.clear();
            self.one.extend(
                src.chunks_exact(self.channels)
                    .map(|frame| if frame[n].is_finite() { frame[n] } else { 0.0 }),
            );
            match speaker {
                Speaker::Out => {}
                Speaker::Middle(both) => {
                    both.process(&mut self.one);
                    add(&mut self.left, &self.one);
                    add(&mut self.right, &self.one);
                }
                Speaker::Side { to_left, to_right } => {
                    self.other.clone_from(&self.one);
                    to_left.process(&mut self.one);
                    to_right.process(&mut self.other);
                    add(&mut self.left, &self.one);
                    add(&mut self.right, &self.other);
                }
            }
        }
        dst.reserve(frames * 2);
        for (l, r) in self.left.iter().zip(&self.right) {
            dst.push(l * self.gain);
            dst.push(r * self.gain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// Numbers that look like noise, the same every time.
    fn noise(count: usize, seed: u64) -> Vec<f32> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..count)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                ((state >> 40) as f32 / (1u64 << 23) as f32 - 1.0) * 0.25
            })
            .collect()
    }

    fn tone(rate: u32, hz: f64, frames: usize, amplitude: f64) -> Vec<f32> {
        (0..frames)
            .map(|n| (amplitude * (TAU * hz * n as f64 / f64::from(rate)).sin()) as f32)
            .collect()
    }

    /// `frames` frames of `channels` channels, each channel what `of` gives for it.
    fn interleaved(channels: usize, frames: usize, of: impl Fn(usize) -> Vec<f32>) -> Vec<f32> {
        let each: Vec<Vec<f32>> = (0..channels).map(of).collect();
        (0..frames)
            .flat_map(|n| each.iter().map(move |channel| channel[n]))
            .collect()
    }

    fn rendered(renderer: &mut Renderer, input: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let mut out = Vec::new();
        renderer.process(input, &mut out);
        let pairs = out.as_chunks::<2>().0;
        (
            pairs.iter().map(|pair| pair[0]).collect(),
            pairs.iter().map(|pair| pair[1]).collect(),
        )
    }

    /// A tone of `hz` in `signal` (its second half, where it has settled): how large
    /// it is, and where it stands in its cycle.
    fn tone_in(signal: &[f32], rate: u32, hz: f64) -> (f64, f64) {
        let from = signal.len() / 2;
        let (mut with_sin, mut with_cos) = (0.0f64, 0.0f64);
        for (n, sample) in signal.iter().enumerate().skip(from) {
            let angle = TAU * hz * n as f64 / f64::from(rate);
            with_sin += f64::from(*sample) * angle.sin();
            with_cos += f64::from(*sample) * angle.cos();
        }
        let count = (signal.len() - from) as f64;
        (
            2.0 * (with_sin * with_sin + with_cos * with_cos).sqrt() / count,
            with_cos.atan2(with_sin),
        )
    }

    fn decibels(ratio: f64) -> f64 {
        20.0 * ratio.max(1e-12).log10()
    }

    fn energy(signal: &[f32]) -> f64 {
        signal.iter().map(|s| f64::from(*s) * f64::from(*s)).sum()
    }

    /// What each ear hears of a click that only the channel `n` of a file of
    /// `channels` plays, at the first rate that was measured, with the renderer's
    /// level taken out again: the response of that channel's speaker at each ear.
    fn click_heard(channels: usize, n: usize) -> (Vec<f32>, Vec<f32>) {
        let set = &measured()[0];
        let frames = set.pairs[0].near.len() + 50;
        let mut renderer = Renderer::new(set.rate, channels, None).expect("known channels");
        let input = interleaved(channels, frames, |channel| {
            let mut samples = vec![0.0; frames];
            samples[0] = if channel == n { 1.0 } else { 0.0 };
            samples
        });
        let (left, right) = rendered(&mut renderer, &input);
        let level = renderer.gain;
        let whole = |ear: Vec<f32>| ear.iter().map(|sample| sample / level).collect();
        (whole(left), whole(right))
    }

    /// Whether `heard` is the response `taps` and nothing after it, to what the
    /// arithmetic of the convolver leaves.
    fn is_response(heard: &[f32], taps: &[f32]) -> bool {
        heard.len() >= taps.len()
            && heard
                .iter()
                .zip(taps.iter().chain(std::iter::repeat(&0.0)))
                .all(|(h, tap)| (h - tap).abs() < 2e-5)
    }

    /// How much later the right ear hears a 500 Hz tone that only the channel `n` of
    /// `channels` plays, in microseconds (negative: earlier), and how much quieter
    /// it hears a tone of 4 kHz, in decibels.
    fn right_ear_after_left(rate: u32, channels: usize, n: usize) -> (f64, f64) {
        let frames = rate as usize / 2;
        let play = |hz: f64| {
            let mut renderer = Renderer::new(rate, channels, None).expect("known channels");
            let input = interleaved(channels, frames, |channel| match channel == n {
                true => tone(rate, hz, frames, 0.25),
                false => vec![0.0; frames],
            });
            let (left, right) = rendered(&mut renderer, &input);
            (tone_in(&left, rate, hz), tone_in(&right, rate, hz))
        };
        let ((_, left_at), (_, right_at)) = play(500.0);
        let mut behind = left_at - right_at;
        while behind > TAU / 2.0 {
            behind -= TAU;
        }
        while behind < -TAU / 2.0 {
            behind += TAU;
        }
        let ((left_size, _), (right_size, _)) = play(4000.0);
        (
            behind / (TAU * 500.0) * 1e6,
            decibels(left_size / right_size),
        )
    }

    #[test]
    fn the_measured_file_is_what_it_was_made_as() {
        let sets = read_sets(MEASURED).expect("the file can be read");
        let rates: Vec<(u32, usize)> = sets
            .iter()
            .map(|set| (set.rate, set.pairs[0].near.len()))
            .collect();
        assert_eq!(rates, [(48_000, 384), (96_000, 768)]);
        for set in &sets {
            let directions: Vec<u32> = set.pairs.iter().map(|pair| pair.azimuth).collect();
            assert_eq!(directions, [0, 15, 30, 90, 110, 135, 180]);
            for pair in &set.pairs {
                assert_eq!(pair.near.len(), pair.far.len());
                let middle = pair.azimuth == 0 || pair.azimuth == 180;
                assert_eq!(pair.near == pair.far, middle, "{} degrees", pair.azimuth);
                // Off the middle, the ear on the speaker's side hears more of it.
                assert!(
                    middle || energy(&pair.near) > 2.0 * energy(&pair.far),
                    "{} degrees at {} Hz",
                    pair.azimuth,
                    set.rate
                );
            }
        }
        // A file cut short or with something behind it is none.
        assert!(read_sets(&MEASURED[..MEASURED.len() - 1]).is_none());
        let mut longer = MEASURED.to_vec();
        longer.push(0);
        assert!(read_sets(&longer).is_none());
        assert!(read_sets(b"ONEUMHR2").is_none());
    }

    #[test]
    fn a_click_in_one_channel_comes_out_as_what_each_ear_heard() {
        let set = &measured()[0];
        let front = set.pairs.iter().find(|pair| pair.azimuth == 30).unwrap();
        let gain = 1.0 / (front.near.iter().sum::<f32>() + front.far.iter().sum::<f32>());
        let frames = front.near.len() + 50;
        let click = |channel: usize| {
            let mut renderer = Renderer::new(set.rate, 2, None).unwrap();
            let input = interleaved(2, frames, |n| {
                let mut samples = vec![0.0; frames];
                samples[0] = if n == channel { 1.0 } else { 0.0 };
                samples
            });
            rendered(&mut renderer, &input)
        };
        let close = |heard: &[f32], taps: &[f32]| {
            heard
                .iter()
                .zip(taps.iter().chain(std::iter::repeat(&0.0)))
                .all(|(h, tap)| (h - tap * gain).abs() < 2e-5)
        };
        let (left, right) = click(0);
        assert!(
            close(&left, &front.near),
            "the left speaker in the left ear"
        );
        assert!(
            close(&right, &front.far),
            "the left speaker in the right ear"
        );
        let (left, right) = click(1);
        assert!(
            close(&left, &front.far),
            "the right speaker in the left ear"
        );
        assert!(
            close(&right, &front.near),
            "the right speaker in the right ear"
        );
    }

    #[test]
    fn the_ear_on_the_speakers_side_hears_it_sooner_and_louder() {
        // The left front speaker: the right ear a few hundred microseconds later (a
        // head is that wide), and much quieter where the head casts a shadow.
        let (later, quieter) = right_ear_after_left(48_000, 2, 0);
        assert!((200.0..500.0).contains(&later), "{later} µs");
        assert!(quieter > 6.0, "{quieter} dB");
        // The right one: the same the other way round, to the sample.
        let (mirrored_later, mirrored_quieter) = right_ear_after_left(48_000, 2, 1);
        assert!((later + mirrored_later).abs() < 1.0, "{mirrored_later} µs");
        assert!((quieter + mirrored_quieter).abs() < 0.01);
        // A speaker at the side (7.1's seventh channel, at 90 degrees) is further
        // from the far ear than one in front.
        let (side_later, _) = right_ear_after_left(48_000, 8, 6);
        assert!(
            side_later > later + 200.0 && side_later < 1100.0,
            "{side_later} µs"
        );
    }

    #[test]
    fn what_is_in_the_middle_stays_in_the_middle() {
        let frames = 4_000;
        // The same in both channels of a stereo file: the same in both ears.
        let both = noise(frames, 3);
        let mut renderer = Renderer::new(44_100, 2, None).unwrap();
        let (left, right) = rendered(&mut renderer, &interleaved(2, frames, |_| both.clone()));
        assert_eq!(left, right);
        assert!(energy(&left) > 0.0);
        // The centre speaker of 5.1, and one channel alone.
        for (channels, channel) in [(6, 2), (1, 0)] {
            let mut renderer = Renderer::new(44_100, channels, None).unwrap();
            let input = interleaved(channels, frames, |n| match n == channel {
                true => both.clone(),
                false => vec![0.0; frames],
            });
            let (left, right) = rendered(&mut renderer, &input);
            assert_eq!(left, right, "{channels} channels");
            assert!(energy(&left) > 0.0);
        }
        // A file of one channel is played by both front speakers: it sounds as the
        // same sound in both channels of a stereo file does.
        let mut one = Renderer::new(44_100, 1, None).unwrap();
        let (mono, _) = rendered(&mut one, &both);
        let most = left
            .iter()
            .zip(&mono)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(most < 2e-5, "{most}");
        // Left and right changed over in the file are changed over in the ears.
        let (a, b) = (noise(frames, 5), noise(frames, 6));
        let mut one = Renderer::new(44_100, 2, None).unwrap();
        let (left, right) = rendered(
            &mut one,
            &interleaved(2, frames, |n| [a.clone(), b.clone()][n].clone()),
        );
        let mut other = Renderer::new(44_100, 2, None).unwrap();
        let (swapped_left, swapped_right) = rendered(
            &mut other,
            &interleaved(2, frames, |n| [b.clone(), a.clone()][n].clone()),
        );
        assert_eq!(left, swapped_right);
        assert_eq!(right, swapped_left);
    }

    #[test]
    fn a_low_note_in_every_channel_comes_out_as_loud_as_it_went_in() {
        for (rate, channels) in [
            (48_000, 1),
            (48_000, 2),
            (44_100, 2),
            (48_000, 6),
            (96_000, 8),
        ] {
            let frames = rate as usize;
            let mut renderer = Renderer::new(rate, channels, None).unwrap();
            let input = interleaved(channels, frames, |_| tone(rate, 60.0, frames, 0.5));
            let (left, right) = rendered(&mut renderer, &input);
            for ear in [&left, &right] {
                let change = decibels(tone_in(ear, rate, 60.0).0 / 0.5);
                assert!(
                    change.abs() < 0.3,
                    "{channels} channels at {rate} Hz: {change} dB"
                );
            }
        }
        // What one speaker of two plays alone is quieter in both ears, and in the
        // far ear more so.
        let rate = 48_000;
        let mut renderer = Renderer::new(rate, 2, None).unwrap();
        let input = interleaved(2, rate as usize, |n| match n {
            0 => tone(rate, 60.0, rate as usize, 0.5),
            _ => vec![0.0; rate as usize],
        });
        let (left, right) = rendered(&mut renderer, &input);
        let near = decibels(tone_in(&left, rate, 60.0).0 / 0.5);
        let far = decibels(tone_in(&right, rate, 60.0).0 / 0.5);
        assert!((-7.0..-4.0).contains(&near), "{near} dB");
        assert!((-9.0..-5.0).contains(&far) && far < near, "{far} dB");
    }

    #[test]
    fn the_front_pair_leaves_the_tone_of_the_music_as_it_is() {
        let rate = 48_000;
        let frames = rate as usize / 2;
        let heard = |hz: f64, in_both: bool| {
            let mut renderer = Renderer::new(rate, 2, None).unwrap();
            let input = interleaved(2, frames, |n| match n == 0 || in_both {
                true => tone(rate, hz, frames, 0.25),
                false => vec![0.0; frames],
            });
            let (left, right) = rendered(&mut renderer, &input);
            (
                tone_in(&left, rate, hz).0 / 0.25,
                tone_in(&right, rate, hz).0 / 0.25,
            )
        };
        // What is in the middle: as loud as it went in, up to 1 kHz.
        for hz in [40.0, 100.0, 200.0, 400.0, 700.0, 1000.0] {
            let (left, right) = heard(hz, true);
            assert_eq!(left, right);
            assert!(decibels(left).abs() < 1.2, "{hz} Hz: {} dB", decibels(left));
        }
        // What one speaker plays: the two ears together get the power it had, from
        // where the head begins to cast its shadow.
        for hz in [1000.0, 2000.0, 4000.0, 6500.0] {
            let (left, right) = heard(hz, false);
            let both = decibels((left * left + right * right).sqrt());
            assert!(both.abs() < 1.0, "{hz} Hz: {both} dB");
            assert!(left > 2.0 * right, "{hz} Hz: the far ear is in the shadow");
        }
        // Two speakers are two: around 1.6 kHz they reach an ear half a cycle apart,
        // and what is in the middle is weaker there (the app says so where it offers
        // the speakers; this is the number it gives).
        let (dip, _) = heard(1640.0, true);
        assert!(
            (-9.5..-6.0).contains(&decibels(dip)),
            "{} dB",
            decibels(dip)
        );
    }

    #[test]
    fn every_channel_of_a_surround_file_is_heard_where_its_speaker_stands() {
        use Place::{Left, Middle, Right};
        let set = &measured()[0];
        let measured_at = |azimuth: u32| {
            set.pairs
                .iter()
                .find(|pair| pair.azimuth == azimuth)
                .expect("a direction that was measured")
        };
        // No two directions were measured alike, at either ear: a channel that is
        // heard as one of them below is heard as no other. (They are thousands of
        // times further apart than what a response is told by.)
        for (n, one) in set.pairs.iter().enumerate() {
            for other in &set.pairs[n + 1..] {
                let apart = |a: &[f32], b: &[f32]| {
                    a.iter()
                        .zip(b)
                        .map(|(x, y)| (x - y).abs())
                        .fold(0.0, f32::max)
                };
                assert!(
                    apart(&one.near, &other.near) > 0.05 && apart(&one.far, &other.far) > 0.05,
                    "{} and {} degrees",
                    one.azimuth,
                    other.azimuth
                );
            }
        }
        // A click in one channel comes out as what the two ears heard of a speaker
        // where that channel's speaker stands: (channels, channel, where).
        let stand = [
            // 5.1: FL FR FC (LFE) and the one surround pair.
            (6, 0, Left(30)),
            (6, 1, Right(30)),
            (6, 2, Middle(0)),
            (6, 4, Left(110)),
            (6, 5, Right(110)),
            // 6.1: its fifth channel stands straight behind, its pair where 5.1's does.
            (7, 2, Middle(0)),
            (7, 4, Middle(180)),
            (7, 5, Left(110)),
            (7, 6, Right(110)),
            // 7.1: a pair behind and a pair at the sides.
            (8, 0, Left(30)),
            (8, 1, Right(30)),
            (8, 2, Middle(0)),
            (8, 4, Left(135)),
            (8, 5, Right(135)),
            (8, 6, Left(90)),
            (8, 7, Right(90)),
        ];
        for (channels, channel, place) in stand {
            let (in_left, in_right) = match place {
                Left(azimuth) => (&measured_at(azimuth).near, &measured_at(azimuth).far),
                Right(azimuth) => (&measured_at(azimuth).far, &measured_at(azimuth).near),
                // (In the middle one response was measured for both ears.)
                Middle(azimuth) => (&measured_at(azimuth).near, &measured_at(azimuth).near),
                Place::Out | Place::Both => unreachable!("no place of a surround speaker"),
            };
            let (left, right) = click_heard(channels, channel);
            assert!(
                is_response(&left, in_left),
                "channel {channel} of {channels} in the left ear: not {place:?}"
            );
            assert!(
                is_response(&right, in_right),
                "channel {channel} of {channels} in the right ear: not {place:?}"
            );
        }
        // The low frequency channel is not heard at all.
        for channels in [6, 7, 8] {
            let (left, right) = click_heard(channels, 3);
            assert_eq!(
                energy(&left) + energy(&right),
                0.0,
                "the low frequency channel of {channels}"
            );
        }
    }

    #[test]
    fn the_speakers_stand_where_the_file_says_they_stand() {
        use Place::{Left, Middle, Out, Right};
        let (l, r, c) = (Left(30), Right(30), Middle(0));
        // 5.1 with its surround pair called "side" (FLAC writes it so) and called
        // "rear" (WAV's usual mask): one pair, at 110 degrees.
        let surround = vec![l, r, c, Out, Left(110), Right(110)];
        assert_eq!(places(6, Some(0b110_0000_1111)), Some(surround.clone()));
        assert_eq!(places(6, Some(0b11_1111)), Some(surround.clone()));
        assert_eq!(places(6, None), Some(surround));
        // 7.1: behind at 135, beside at 90, in the order of the bits; and eight
        // channels without positions are 7.1 in that order.
        let with_two_pairs = vec![l, r, c, Out, Left(135), Right(135), Left(90), Right(90)];
        assert_eq!(
            places(8, Some(0b110_0011_1111)),
            Some(with_two_pairs.clone())
        );
        assert_eq!(places(8, None), Some(with_two_pairs));
        // 6.1 (FL FR FC LFE, one speaker straight behind, and one surround pair): that
        // pair stands at 110 degrees like every pair that is the only one, whether
        // the file names its positions or only has seven channels.
        let with_one_behind = vec![l, r, c, Out, Middle(180), Left(110), Right(110)];
        assert_eq!(
            places(7, Some(0b111_0000_1111)),
            Some(with_one_behind.clone())
        );
        assert_eq!(places(7, None), Some(with_one_behind));
        // 2.1: the third channel is no centre.
        assert_eq!(places(3, Some(0b1011)), Some(vec![l, r, Out]));
        assert_eq!(places(3, None), Some(vec![l, r, c]));
        // Bits that do not name one position for each channel count for nothing.
        assert_eq!(places(4, Some(0b11)), places(4, None));
        // Stereo and mono are what they are whatever a file says.
        assert_eq!(places(2, Some(0b11)), Some(vec![l, r]));
        assert_eq!(places(1, Some(0b100)), Some(vec![Place::Both]));
        // Nothing is known for nine channels without positions, nor for none.
        assert_eq!(places(9, None), None);
        assert_eq!(places(0, None), None);
        assert!(Renderer::new(48_000, 9, None).is_none());
        // How many speakers play, for the signal path.
        assert_eq!(speakers(2, None), Some(2));
        assert_eq!(speakers(6, None), Some(5));
        assert_eq!(speakers(8, None), Some(7));
        assert_eq!(speakers(1, None), Some(2));
        assert_eq!(speakers(3, Some(0b1011)), Some(2));
        assert_eq!(speakers(9, None), None);
    }

    #[test]
    fn at_other_rates_the_speakers_are_the_same_speakers() {
        let (later, quieter) = right_ear_after_left(48_000, 2, 0);
        for rate in [22_050, 32_000, 44_100, 88_200, 96_000, 176_400, 192_000] {
            let (later_here, quieter_here) = right_ear_after_left(rate, 2, 0);
            assert!(
                (later_here - later).abs() < 15.0,
                "{rate} Hz: {later_here} µs, {later} µs as measured"
            );
            assert!(
                (quieter_here - quieter).abs() < 0.5,
                "{rate} Hz: {quieter_here} dB, {quieter} dB as measured"
            );
        }
    }

    #[test]
    fn however_it_is_fed_what_comes_out_is_the_same() {
        let (rate, channels, frames) = (44_100, 6, 6_000);
        let input = interleaved(channels, frames, |n| noise(frames, 20 + n as u64));
        let mut whole = Vec::new();
        Renderer::new(rate, channels, None)
            .unwrap()
            .process(&input, &mut whole);
        assert_eq!(whole.len(), frames * 2);
        for piece in [1usize, 7, 64, 333, 4_096] {
            let mut renderer = Renderer::new(rate, channels, None).unwrap();
            let mut out = Vec::new();
            for chunk in input.chunks(piece * channels) {
                renderer.process(chunk, &mut out);
            }
            let most = whole
                .iter()
                .zip(&out)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert_eq!(out.len(), whole.len());
            assert!(most < 2e-5, "in pieces of {piece}: {most}");
        }
        // What is no number goes in as silence, and nothing that is none comes out.
        let mut renderer = Renderer::new(rate, 2, None).unwrap();
        let mut out = Vec::new();
        renderer.process(&[f32::NAN, 0.5, f32::INFINITY, -0.5, 0.25, 0.25], &mut out);
        assert!(out.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn a_renderer_is_for_every_file_whose_speakers_stand_where_its_own_do() {
        let rate = 44_100;
        // Stereo is stereo whether a file names its two positions (FLAC does) or
        // none (WavPack): the song after goes on in the speakers of the one before.
        let stereo = Renderer::new(rate, 2, None).unwrap();
        assert!(stereo.is_for(rate, 2, None));
        assert!(stereo.is_for(rate, 2, Some(0b11)));
        assert!(
            Renderer::new(rate, 2, Some(0b11))
                .unwrap()
                .is_for(rate, 2, None)
        );
        // 5.1 with its surround pair called "rear", called "side", and without
        // positions: one arrangement, whichever of them the renderer was made for.
        let ways = [Some(0b11_1111), Some(0b110_0000_1111), None];
        for made_for in ways {
            let surround = Renderer::new(rate, 6, made_for).unwrap();
            for layout in ways {
                assert!(surround.is_for(rate, 6, layout), "{made_for:?}, {layout:?}");
            }
        }
        // Six channels whose speakers stand elsewhere (one behind in place of the low
        // frequency channel), another number of channels, another rate, and channels
        // nothing is known for: not the same.
        let surround = Renderer::new(rate, 6, None).unwrap();
        assert!(!surround.is_for(rate, 6, Some(0b111_0000_0111)));
        assert!(!surround.is_for(rate, 8, None));
        assert!(!surround.is_for(rate, 2, None));
        assert!(!surround.is_for(48_000, 6, None));
        assert!(!stereo.is_for(48_000, 2, None));
        assert!(!stereo.is_for(rate, 1, None));
        assert!(!stereo.is_for(rate, 9, None));
    }
}
