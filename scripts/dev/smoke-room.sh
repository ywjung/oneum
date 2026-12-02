# Sourced by the smoke tests: the checks of room correction and of the virtual
# speakers, which are the same on every system. They use the caller's `ui` and `check`.
#
#   room_file <where to write it>      makes an impulse response file there
#   room_checks <the file as the app reaches it>
#   speakers_checks                    the virtual speakers switched on and off
#
# To be called while a song plays. The response is one that changes little (half as
# loud, nothing else): what is checked is that it is taken in, kept, applied to what
# plays, switched off and on, and taken away with its file.
room_file() {
  python3 - "$1" <<'PY'
import struct, sys, wave
with wave.open(sys.argv[1], "wb") as out:
    out.setnchannels(2)
    out.setsampwidth(2)
    out.setframerate(44100)
    frames = [(16384, 16384)] + [(0, 0)] * 63
    out.writeframes(b"".join(struct.pack("<hh", left, right) for left, right in frames))
PY
}
room_checks() {
  ui "menu room_import $1" 'wait 2500' 'dump rm1.json'
  check rm1.json 'd["room"]["kept"] == "room" and d["room"]["enabled"] and d["room"]["applied"] == "room" and d["room"]["kept_in_file"]' "room correction: an impulse response is imported, kept and applied"
  check rm1.json 'd["state"] == "Playing" and d["underruns"] == 0 and any(stage.startswith(("룸 보정", "Room correction")) for stage in (d["signal_path"] or []))' "the song plays on through it, and the signal path says so"
  ui 'menu room_toggle' 'wait 2000' 'dump rm2.json' 'menu room_toggle' 'wait 2000' 'dump rm3.json'
  check rm2.json 'not d["room"]["enabled"] and d["room"]["applied"] is None and d["room"]["kept"] == "room" and d["state"] == "Playing"' "switched off, it is kept and not applied"
  check rm3.json 'd["room"]["applied"] == "room" and d["state"] == "Playing" and d["underruns"] == 0' "switched on again, from what was kept"
  ui "menu room_import $1.not-there" 'wait 800' 'dump rm4.json' 'menu room_remove' 'wait 1500' 'dump rm5.json'
  check rm4.json 'd["room"]["applied"] == "room" and d["toast"]' "a file that is no sound is refused, and what was there stays"
  check rm5.json 'd["room"]["kept"] is None and d["room"]["applied"] is None and not d["room"]["kept_in_file"] and d["state"] == "Playing"' "taken away, with the file it was kept in"
}
# The virtual speakers, with crossfeed set (so that its place in the signal path can
# be seen to be taken): switched on, the song that plays starts over where it is and
# the signal path names the speakers and no crossfeed beside them; switched off, it
# plays on as it was, with the crossfeed again. (That the sound goes through them is
# for the tests of the audio to say, and that they stand where the channel mapping
# stood for the unit test of the signal path: the songs here have two channels.)
speakers_checks() {
  ui 'menu crossfeed Medium' 'wait 800' 'dump vs0.json' 'menu spatial_toggle' 'wait 2000' 'dump vs1.json' \
     'menu spatial_toggle' 'wait 2000' 'dump vs2.json' 'menu crossfeed Off' 'wait 800' 'dump vs3.json'
  check vs0.json 'd["crossfeed"] == "Medium" and any(stage.startswith(("크로스피드", "Crossfeed")) for stage in (d["signal_path"] or []))' "crossfeed is set, and the signal path names it"
  check vs1.json 'd["spatial"] == {"on": True, "applied": True} and d["state"] == "Playing" and d["underruns"] == 0' "virtual speakers: switched on, the song plays on"
  check vs1.json 'd["crossfeed"] == "Medium" and any(stage.startswith(("가상 스피커", "Virtual speakers")) for stage in (d["signal_path"] or [])) and not any(stage.startswith(("크로스피드", "Crossfeed")) for stage in (d["signal_path"] or []))' "…and the signal path names them in place of the crossfeed, which stays set"
  check vs2.json 'd["spatial"] == {"on": False, "applied": False} and d["state"] == "Playing" and not any(stage.startswith(("가상 스피커", "Virtual speakers")) for stage in (d["signal_path"] or [])) and any(stage.startswith(("크로스피드", "Crossfeed")) for stage in (d["signal_path"] or []))' "switched off, the song plays on as it was, with the crossfeed again"
  check vs3.json 'd["crossfeed"] == "Off" and not any(stage.startswith(("크로스피드", "Crossfeed")) for stage in (d["signal_path"] or []))' "crossfeed off again"
}
