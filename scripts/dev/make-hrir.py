#!/usr/bin/env python3
"""Makes the head responses the app's virtual speakers are made of
(assets/spatial/sadie2-d1.hrir) from the SADIE II database.

The source is subject D1 of the SADIE II database (University of York, AudioLab;
Apache License 2.0; https://doi.org/10.5281/zenodo.12092466, file D1.zip): a dummy head
measured in an anechoic room, one two-channel WAV file for each direction, left ear
first. This script needs the folder D1/D1_HRIR_WAV of that archive, unpacked. It uses
nothing but Python's own library.

What is taken, and what is done to it (nothing else is):

* The directions a speaker stands in, on the level of the ears: straight ahead, 15, 30,
  90, 110 and 135 degrees to the left, and straight behind. The measurements at 48 kHz
  and at 96 kHz (the database's own two; its 44.1 kHz files were made from these).
* Of each measurement the left ear is the ear on the speaker's side and the right ear
  the one on the far side. A speaker on the right is the same two responses with the
  ears changed over (the app does that), so that what is in the middle stays there.
  Ahead and behind, both ears have the left ear's response.
* The silence before the sound arrives is cut, the same number of samples from every
  response of a rate, so that the time between the two ears and between the speakers
  stays what was measured. A third of a millisecond is left in front of the earliest
  arrival, and half of that fades in.
* The last two thirds of a millisecond fade out (the files end where their makers cut
  them, a little before the response has died away).
* One equalizer for all of them, the same for both ears and every direction, so that
  every difference between the ears and between the speakers stays what was measured:
  it makes the front pair (30 degrees left and right) leave the tone of the music as
  it is. A dummy head hears a speaker in front with the colour of its outer ear, and
  what both front speakers play adds up in each ear at low frequencies; left as
  measured, a voice in the middle of a recording came out with its middle five
  decibels under its low notes. The equalizer is one over what an ear gets from the
  front pair, in thirds of an octave: both speakers added as they arrive (in step) up
  to 400 Hz, their powers added from 1 kHz on (where they are in step no more, and
  following every dip would undo what makes two speakers two), between the two a
  blend. It holds what it is at 18 kHz above that (it does not chase the measuring
  speaker's roll-off), never moves anything by more than 12 dB, and is minimum phase
  (it adds no delay and nothing before the sound). After it the two responses of the
  front pair add up to one at the lowest frequencies.

The file: "ONEUMHR1", the number of rates; then for each rate the rate, the number of
taps and the number of directions; then for each direction its angle to the left in
degrees, the taps of the near ear and the taps of the far ear. Numbers are 32 bit,
little endian; taps are floating point.

Usage: make-hrir.py <.../D1/D1_HRIR_WAV> <out file>
"""
import cmath
import math
import os
import struct
import sys

AZIMUTHS = [0, 15, 30, 90, 110, 135, 180]
RATES = [("48K_24bit", 48_000), ("96K_24bit", 96_000)]
# Where a response begins: its first sample this large, as a part of the largest
# sample of all the responses of the rate.
BEGINS_AT = 0.01
# The equalizer: the front pair it is made for, where the two speakers are added in
# step and where by power, where it stops following the measurement, and how far it
# may move anything.
FRONT = 30
IN_STEP_TO_HZ, BY_POWER_FROM_HZ = 400.0, 1000.0
HOLD_FROM_HZ = 18_000.0
MOST_DB = 12.0
# Its length in seconds (it has died away by a thousandth of that), and how long a
# response is after it.
EQ_SECONDS = 0.004
KEPT_SECONDS = 0.008


def read_wav(path):
    """The samples of a PCM WAV file as rows of floats, and its rate."""
    with open(path, "rb") as file:
        data = file.read()
    if data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise SystemExit(f"{path}: not a WAV file")
    at, form, body = 12, None, None
    while at + 8 <= len(data):
        name, size = data[at:at + 4], struct.unpack("<I", data[at + 4:at + 8])[0]
        chunk = data[at + 8:at + 8 + size]
        if name == b"fmt ":
            form = struct.unpack("<HHIIHH", chunk[:16])
        elif name == b"data":
            body = chunk
        at += 8 + size + (size & 1)
    if form is None or body is None:
        raise SystemExit(f"{path}: no sound in it")
    _, channels, rate, _, _, bits = form
    width = bits // 8
    if bits not in (16, 24):
        raise SystemExit(f"{path}: {bits} bit samples are not read here")
    full = float(1 << (bits - 1))
    samples = [
        int.from_bytes(body[i:i + width], "little", signed=True) / full
        for i in range(0, len(body) - width + 1, width)
    ]
    return rate, [samples[i:i + channels] for i in range(0, len(samples), channels)]


def file_of(azimuth):
    return f"azi_{azimuth},0_ele_0,0.wav"


def transform(values, inverse=False):
    """The Fourier transform of a list whose length is a power of two."""
    n = len(values)
    out = [complex(v) for v in values]
    j = 0
    for i in range(1, n):
        bit = n >> 1
        while j & bit:
            j ^= bit
            bit >>= 1
        j |= bit
        if i < j:
            out[i], out[j] = out[j], out[i]
    size = 2
    while size <= n:
        turn = cmath.exp((2j if inverse else -2j) * math.pi / size)
        for start in range(0, n, size):
            w = 1 + 0j
            for k in range(size // 2):
                a, b = out[start + k], out[start + k + size // 2] * w
                out[start + k], out[start + k + size // 2] = a + b, a - b
                w *= turn
        size *= 2
    return [v / n for v in out] if inverse else out


def spectrum(taps, size):
    return transform(list(taps) + [0.0] * (size - len(taps)))


def in_thirds(power):
    """`power` (one value for each frequency from 0 to half the rate) averaged over a
    third of an octave around each frequency."""
    sums = [0.0]
    for value in power:
        sums.append(sums[-1] + value)
    out = [power[0]]
    for k in range(1, len(power)):
        low = max(1, math.ceil(k * 2 ** (-1 / 6)))
        high = min(len(power) - 1, math.floor(k * 2 ** (1 / 6)))
        out.append((sums[high + 1] - sums[low]) / (high + 1 - low))
    return out


def equalizer(near, far, rate):
    """The taps of the equalizer for the front pair (see the top of this file), and
    what it does at a few frequencies."""
    size = 1
    while size < rate // 5:
        size *= 2
    half = size // 2
    near_s, far_s = spectrum(near, size), spectrum(far, size)
    in_step = in_thirds([abs(near_s[k] + far_s[k]) ** 2 for k in range(half + 1)])
    by_power = in_thirds(
        [abs(near_s[k]) ** 2 + abs(far_s[k]) ** 2 for k in range(half + 1)]
    )
    hz = rate / size
    span = math.log(BY_POWER_FROM_HZ / IN_STEP_TO_HZ)
    gains = []
    for k in range(half + 1):
        f = k * hz
        if f <= IN_STEP_TO_HZ:
            part = 1.0
        elif f >= BY_POWER_FROM_HZ:
            part = 0.0
        else:
            part = 0.5 + 0.5 * math.cos(math.pi * math.log(f / IN_STEP_TO_HZ) / span)
        gains.append(1.0 / math.sqrt(part * in_step[k] + (1.0 - part) * by_power[k]))
    held = gains[min(half, round(HOLD_FROM_HZ / hz))]
    least, most = gains[0] * 10 ** (-MOST_DB / 20), gains[0] * 10 ** (MOST_DB / 20)
    for k in range(half + 1):
        if k * hz > HOLD_FROM_HZ:
            gains[k] = held
        gains[k] = min(max(gains[k], least), most)
    # Minimum phase: the logarithm of the gains, turned so that nothing of it lies
    # before the beginning, is the logarithm of the filter.
    logs = [math.log(gains[k if k <= half else size - k]) for k in range(size)]
    folded = [v.real for v in transform(logs, inverse=True)]
    for k in range(1, half):
        folded[k] *= 2.0
    for k in range(half + 1, size):
        folded[k] = 0.0
    taps = [
        v.real
        for v in transform([cmath.exp(v) for v in transform(folded)], inverse=True)
    ]
    length = round(EQ_SECONDS * rate)
    last = max(abs(v) for v in taps[length:half])
    taps = taps[:length]
    fade = length // 4
    for n in range(fade):
        taps[-1 - n] *= 0.5 - 0.5 * math.cos(math.pi * (n + 0.5) / fade)
    note = ", ".join(
        f"{f} Hz {20 * math.log10(gains[round(f / hz)] / gains[0]):+.1f}"
        for f in (100, 400, 1000, 2000, 4000, 8000, 12000, 16000)
    )
    print(f"  equalizer: {length} taps (what is cut of it is under {last:.1e}); dB: {note}")
    return taps


def convolved(a, b):
    out = [0.0] * (len(a) + len(b) - 1)
    for i, x in enumerate(a):
        if x != 0.0:
            for j, y in enumerate(b):
                out[i + j] += x * y
    return out


def faded_out(taps, length, fade):
    taps = list(taps[:length])
    for n in range(fade):
        taps[-1 - n] *= 0.5 - 0.5 * math.cos(math.pi * (n + 0.5) / fade)
    return taps


def main():
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    source, out = sys.argv[1], sys.argv[2]
    sets = []
    for folder, rate in RATES:
        pairs = []
        for azimuth in AZIMUTHS:
            found, frames = read_wav(os.path.join(source, folder, file_of(azimuth)))
            if found != rate or len(frames[0]) != 2:
                raise SystemExit(f"{folder}/{file_of(azimuth)}: not what was expected")
            near = [frame[0] for frame in frames]
            far = near if azimuth in (0, 180) else [frame[1] for frame in frames]
            pairs.append((azimuth, near, far))
        most = max(abs(s) for _, near, far in pairs for s in near + far)
        begins = min(
            next(n for n, s in enumerate(taps) if abs(s) >= BEGINS_AT * most)
            for _, near, far in pairs
            for taps in (near, far)
        )
        lead = rate // 3000
        cut = max(begins - lead, 0)
        fade_in, fade_out = lead // 2, rate // 1500
        lost = max(abs(s) for _, near, far in pairs for s in near[:cut] + far[:cut])
        print(
            f"{rate} Hz: {cut} samples cut in front "
            f"(the largest of them {20 * math.log10(lost / most):.1f} dB under the peak)"
        )
        trimmed = []
        for azimuth, near, far in pairs:
            both = []
            for taps in (near, far):
                taps = faded_out(taps[cut:], len(taps) - cut, fade_out)
                for n in range(fade_in):
                    taps[n] *= 0.5 - 0.5 * math.cos(math.pi * (n + 0.5) / fade_in)
                both.append(taps)
            trimmed.append((azimuth, both[0], both[1]))
        front = next(pair for pair in trimmed if pair[0] == FRONT)
        eq = equalizer(front[1], front[2], rate)
        length = round(KEPT_SECONDS * rate)
        kept = []
        for azimuth, near, far in trimmed:
            near_eq = faded_out(convolved(near, eq), length, fade_out)
            far_eq = near_eq if azimuth in (0, 180) else faded_out(
                convolved(far, eq), length, fade_out
            )
            kept.append((azimuth, near_eq, far_eq))
        front = next(pair for pair in kept if pair[0] == FRONT)
        print(
            f"  {length} taps; the front pair adds up to "
            f"{sum(front[1]) + sum(front[2]):.4f} at the lowest frequencies"
        )
        sets.append((rate, kept))
    data = bytearray(b"ONEUMHR1")
    data += struct.pack("<I", len(sets))
    for rate, kept in sets:
        data += struct.pack("<III", rate, len(kept[0][1]), len(kept))
        for azimuth, near, far in kept:
            data += struct.pack("<I", azimuth)
            data += struct.pack(f"<{len(near)}f", *near)
            data += struct.pack(f"<{len(far)}f", *far)
    with open(out, "wb") as file:
        file.write(data)
    print(f"{out}: {len(data)} bytes")


if __name__ == "__main__":
    main()
