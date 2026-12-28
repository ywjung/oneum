#!/bin/sh
# End-to-end smoke test of the packaged app: launches it against a fresh throw-away
# profile and a synthetic library, drives the real UI through the verification channel
# (src/ui/automation.rs) and checks the state it reports. Silent: app volume 0, no media
# session. Needs ffmpeg for the test library.
#
#   scripts/dev/smoke.sh            # debug build
#   scripts/dev/smoke.sh --release
set -eu
cd "$(dirname "$0")/../.."
MODE=${1:-}
WORK=$(mktemp -d /tmp/oneum-smoke.XXXXXX)
MUSIC="$WORK/music"
PROFILE="$WORK/profile"
DLNA_PID=
. scripts/dev/smoke-webdav.sh
. scripts/dev/smoke-lyrics.sh
. scripts/dev/smoke-room.sh
trap 'pkill -f "dist/dev/OnEum.app/Contents/MacOS/OnEum" 2>/dev/null || true; [ -z "$DLNA_PID" ] || kill "$DLNA_PID" 2>/dev/null || true; for p in $DAV_PIDS; do kill "$p" 2>/dev/null || true; done; rm -rf "$WORK"' EXIT

echo "== generating test library"
scripts/dev/gen-test-library.sh "$MUSIC" >/dev/null
echo "== launching"
# shellcheck disable=SC2086
scripts/dev/run.sh "$PROFILE" $MODE >/dev/null
ui() { scripts/dev/ui.sh "$PROFILE" "$@"; }
check() { # check <dump-file> <python expression over d> <description>
  python3 - "$PROFILE/$1" "$2" "$3" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
ok = bool(eval(sys.argv[2], {"d": d}))
print(("  ok   " if ok else "  FAIL ") + sys.argv[3])
if not ok:
    print("       state:", {k: d[k] for k in ("nav", "rows", "query", "state", "current", "position_ms", "queue_len", "queue_index", "shuffle", "repeat", "library_tracks", "toast")})
    print("       audio:", {k: d.get(k) for k in ("volume", "meter", "spectrum_peak_hz", "output_rate", "replaygain_mode", "peak_limited_frames", "underruns")})
    sys.exit(1)
PY
}

# Transport button centres for a 1180x760 window without a side panel.
SHUFFLE="508 710"; PREV="547 710"; PLAY="590 710"; NEXT="633 710"; REPEAT="672 710"

echo "== first run"
# 'front' keeps the window above others without taking keyboard focus: a fully covered
# window is not painted and would not process the scripted input.
ui 'front' 'resize 1180 760' 'wait 400' 'volume 0' 'dump a.json'
check a.json 'd["library_tracks"] == 0 and d["state"] == "Idle"' "starts with an empty library, idle"

echo "== add a folder (Finder open path)"
ui "open $MUSIC" 'wait 2500' 'dump b.json'
check b.json 'd["library_tracks"] == 20 and not d["scan_running"]' "20 tracks scanned (1 unreadable file skipped)"
check b.json 'd["albums"] == 7' "albums grouped (mixed-tag album merged, same-title albums kept apart)"

echo "== search"
ui 'click 200 20' 'wait 200' 'click 200 20' 'text 이유' 'wait 400' 'dump c1.json' 'key Escape' 'wait 300' 'dump c2.json' \
   'click 200 20' 'text ㅇㅇㅇ' 'wait 400' 'dump c3.json' 'key Escape' 'wait 300' \
   'click 200 20' 'text beatles together' 'wait 400' 'dump c4.json' 'key Escape' 'wait 300'
check c1.json 'd["rows"] == 4 and d["text_focus"]' "Korean partial search finds 4 songs"
check c2.json 'd["rows"] == 20 and d["query"] == "" and not d["text_focus"]' "Escape clears the search"
check c3.json 'd["rows"] == 4' "choseong search"
check c4.json 'd["rows"] == 1 and d["first_rows"] == ["Come Together"]' "multi-word search"
ui 'click 200 20' 'text artist:beatles' 'wait 400' 'dump c5.json' 'key Escape' 'wait 300' \
   'click 200 20' 'text year:2019-2020' 'wait 400' 'dump c6.json' 'key Escape' 'wait 300' \
   'click 200 20' 'text 장르:가요 format:mp3' 'wait 400' 'dump c7.json' 'key Escape' 'wait 300'
check c5.json 'd["rows"] == 6' "field search: artist:"
check c6.json 'd["rows"] == 4' "field search: a range of years"
check c7.json 'd["rows"] == 2' "field search: genre in Korean and format together"

echo "== playback"
ui 'dclick 400 93' 'wait 1500' 'dump p1.json'
check p1.json 'd["state"] == "Playing" and d["current"] == d["first_rows"][0] and d["queue_len"] == 20 and d["queue_index"] == 0' "double-click plays and queues the list"
check p1.json 'd["underruns"] == 0 and d["output_device"]' "audio reaches an output device without underruns"
ui 'key Space' 'wait 300' 'dump p2.json' 'key Space' 'wait 500' 'dump p3.json'
check p2.json 'd["state"] == "Paused"' "Space pauses"
check p3.json 'd["state"] == "Playing"' "Space resumes"
ui "click $NEXT" 'wait 900' 'dump p4.json'
check p4.json 'd["queue_index"] == 1 and d["state"] == "Playing"' "next button"
ui 'click 590 743' 'wait 900' 'dump p5.json'
check p5.json 'd["position_ms"] > 0.3 * d["duration_ms"]' "click on the seek bar seeks"
ui "click $PREV" 'wait 700' 'dump p6.json'
check p6.json 'd["queue_index"] == 1 and d["position_ms"] < 3000' "previous after 3 s restarts the track"
ui "click $PREV" 'wait 700' 'dump p7.json'
check p7.json 'd["queue_index"] == 0' "previous within 3 s goes to the previous track"

echo "== skip within a song, stop after the song"
# Controls ▸ Skip Ahead/Back, then "Stop After Current Song": taken back by another
# song, and carried out on the second song (26 s long, skipped ahead to its last seconds).
ui 'menu seek_forward' 'wait 800' 'dump sk1.json' 'menu seek_back' 'wait 800' 'dump sk2.json' \
   'menu stop_after_current' 'wait 300' 'dump sk3.json' "click $NEXT" 'wait 900' 'dump sk4.json' \
   'menu stop_after_current' 'wait 200' 'menu seek_forward' 'wait 300' 'menu seek_forward' 'wait 300' \
   'menu seek_forward' 'wait 300' 'menu seek_forward' 'wait 400' 'dump sk5.json' 'wait 6500' 'dump sk6.json' \
   'key Space' 'wait 800' 'dump sk7.json'
check sk1.json 'd["position_ms"] >= 5000' "skip ahead moves 5 s on"
check sk2.json 'd["position_ms"] < 4000' "skip back moves 5 s back"
check sk3.json 'd["stop_after_current"] and d["state"] == "Playing"' "stop after the current song is marked"
check sk4.json 'd["queue_index"] == 1 and not d["stop_after_current"]' "…and another song takes the mark away"
check sk5.json 'd["stop_after_current"] and d["position_ms"] >= 20000' "marked again, near the end of the song"
check sk6.json 'd["state"] == "Paused" and d["queue_index"] == 2 and d["position_ms"] == 0 and not d["stop_after_current"]' "playback stops at the end of that song with the next one ready"
check sk7.json 'd["state"] == "Playing" and d["queue_index"] == 2' "Space goes on from there"
ui 'menu sleep_15' 'wait 400' 'dump sl1.json' 'menu sleep_off' 'wait 300' 'dump sl2.json'
check sl1.json 'd["sleep_in_s"] is not None and 890 <= d["sleep_in_s"] <= 900 and d["state"] == "Playing"' "the sleep timer counts down from 15 minutes"
check sl2.json 'd["sleep_in_s"] is None and d["state"] == "Playing"' "…and can be switched off"

echo "== the new shortcuts, as key presses handed to the menu bar"
# Key codes: 124/123 = right/left arrow, 47 = period. The last press (Command-period,
# without Shift) is a control: no menu item may take it.
ui 'menukey 124 cmd alt' 'wait 800' 'dump mk1.json' 'menukey 123 cmd alt' 'wait 800' 'dump mk2.json' \
   'menukey 47 cmd shift' 'wait 300' 'dump mk3.json' 'menukey 47 cmd shift' 'wait 300' 'menukey 47 cmd' 'wait 200' 'dump mk4.json'
check mk1.json 'd["position_ms"] >= 5000' "Option-Command-Right skips ahead"
check mk2.json 'd["position_ms"] < 4500' "Option-Command-Left skips back"
check mk3.json 'd["stop_after_current"]' "Shift-Command-period marks the song as the last one"
check mk4.json 'not d["stop_after_current"] and d["menu_keys"] == [True, True, True, True, False]' "…and takes the mark back; Command-period alone is nobody's shortcut"

echo "== a section of the song, repeated"
# Controls ▸ Mark Section to Repeat (A–B): the first time marks where the section
# begins, the second where it ends. Left alone for more than twice its length, the
# song still stands inside it. The third time gives it up.
ui 'menu repeat_section' 'wait 1500' 'dump ab1.json' 'menu repeat_section' 'wait 300' 'dump ab2.json' \
   'wait 3500' 'dump ab3.json' 'menu repeat_section' 'wait 300' 'dump ab4.json'
check ab1.json 'd["section"] is not None and d["section"][1] is None and d["state"] == "Playing"' "the beginning of a section is marked"
check ab2.json 'd["section"][1] is not None and 1000 <= d["section"][1] - d["section"][0] <= 2500' "…and its end, about a second and a half on"
# (Going back to the beginning of the section is a seek: for a moment of every round
# the state says so.)
check ab3.json 'd["state"] in ("Playing", "Seeking") and d["section"][0] - 300 <= d["position_ms"] <= d["section"][1] + 500' "left alone, the song plays inside the section, over and over"
check ab4.json 'd["section"] is None and d["state"] in ("Playing", "Seeking")' "the third time gives the section up"

echo "== stars"
# A rating for the song that is playing, kept in the app's database only: the song is
# found by it, and the rating is taken away again.
ui 'menu rate_current 4' 'wait 500' 'dump rt1.json' 'click 200 20' 'text rating:>=4' 'wait 400' 'dump rt2.json' 'key Escape' 'wait 300' \
   'menu rate_current 0' 'wait 500' 'dump rt3.json'
check rt1.json 'd["current_rating"] == 4' "the song that is playing is given four stars"
check rt2.json 'd["rows"] == 1 and d["first_rows"] == [d["current"]]' "…and is found by them (rating:>=4)"
check rt3.json 'd["current_rating"] == 0 and d["rows"] == 20 and d["query"] == ""' "the stars are taken away again"
# A search may say its own order and number; and the shuffle that goes by stars is
# switched on and off.
ui 'click 200 20' 'text sort:-title limit:3' 'wait 500' 'dump so1.json' 'key Escape' 'wait 300' \
   'menu shuffle_by_rating' 'wait 300' 'dump so2.json' 'menu shuffle_by_rating' 'wait 300' 'dump so3.json'
check so1.json 'd["rows"] == 3 and d["first_rows"] == sorted(d["first_rows"], reverse=True)' "a search that says \"sort:-title limit:3\" gives three songs, the last titles first"
check so2.json 'd["shuffle_by_rating"] and d["rows"] == 20' "shuffling by stars is switched on"
check so3.json 'not d["shuffle_by_rating"]' "…and off again"
# The stars of Song Info are pressed: the fifth gives five, the same one again none.
# (The panel is put away through the queue button: it opens the queue in its place,
# and closes that.)
ui 'menu song_info' 'wait 800' 'click 973 460' 'wait 600' 'dump rt4.json' 'click 973 460' 'wait 600' 'dump rt5.json' \
   'click 1118 20' 'wait 300' 'click 1118 20' 'wait 400' 'dump rt6.json'
check rt4.json 'd["right_panel"] == "Info" and d["current_rating"] == 5' "a click on the fifth star of Song Info gives five stars"
check rt5.json 'd["current_rating"] == 0' "…and a click on the last star that is filled takes them away"
check rt6.json 'd["right_panel"] != "Info" and d["right_panel"] != "Queue"' "the panel is put away again"
# Crossfade between songs: the setting reaches the player, and is taken back. (What it
# does to the sound is the business of the audio tests, which compare samples.)
ui 'menu crossfade 4' 'wait 400' 'dump cf1.json' 'menu crossfade 0' 'wait 400' 'dump cf2.json'
check cf1.json 'd["crossfade_secs"] == 4 and d["state"] == "Playing"' "crossfade is set to four seconds while a song plays"
check cf2.json 'd["crossfade_secs"] == 0 and d["state"] == "Playing"' "…and switched off again"
# Playback speed: the song goes on at the new speed from where it was (which is a
# seek: for a moment the state says so), one and a half times as fast as the clock,
# and at its own speed again. (Length and pitch are the business of the audio tests.)
ui 'menu speed 150' 'wait 900' 'dump sp1.json' 'wait 2000' 'dump sp2.json' 'menu speed 100' 'wait 900' 'dump sp3.json'
check sp1.json 'd["speed_percent"] == 150 and d["state"] in ("Playing", "Seeking")' "the playback speed is set to 1.5× while a song plays"
if python3 - "$PROFILE/sp1.json" "$PROFILE/sp2.json" <<'PY'
import json, sys
a, b = (json.load(open(f)) for f in sys.argv[1:3])
moved = b["position_ms"] - a["position_ms"]
assert b["state"] == "Playing" and b["underruns"] == a["underruns"], (b["state"], b["underruns"])
# Two seconds of the clock (and what the script's own steps take): three of the song.
assert 2700 <= moved <= 4200, moved
PY
then echo "  ok   …and the song moves one and a half times as fast as the clock, without a break in the sound"
else echo "  FAIL the song does not move at 1.5× (see sp1.json, sp2.json)"; exit 1
fi
check sp3.json 'd["speed_percent"] == 100 and d["state"] in ("Playing", "Seeking")' "…and at its own speed again"
# The song is taken back to its beginning: the sections above took a quarter of a
# minute of it, and what follows was timed for a song that had only just begun (it
# must not end in the middle of a later check).
ui "click $PREV" 'wait 700' 'dump cf3.json'
check cf3.json 'd["queue_index"] == 2 and d["position_ms"] < 3000 and d["state"] == "Playing"' "the song is started over, for the checks that follow"

echo "== mini player"
# View ▸ Mini Player: the window becomes as small as the player bar, which goes on
# working (Space pauses and plays); its button at the right brings the full window
# back. ('front' again afterwards: the mini player sets the window's level itself.)
ui 'menu mini_player' 'wait 1200' 'dump mp1.json' 'key Space' 'wait 400' 'dump mp2.json' 'key Space' 'wait 600' 'dump mp3.json' \
   'click 619 38' 'wait 1200' 'dump mp4.json' 'front' 'wait 300'
check mp1.json 'd["mini"] and d["window_size"] == [640.0, 76.0] and d["state"] == "Playing"' "the mini player: the window is the player bar, and the song plays on"
check mp2.json 'd["state"] == "Paused" and d["mini"]' "Space pauses in it"
check mp3.json 'd["state"] == "Playing"' "…and plays again"
check mp4.json 'not d["mini"] and d["window_size"] == [1180.0, 760.0] and d["nav"] == "Songs" and d["rows"] == 20' "its button brings the full window back as it was"

echo "== zoom"
# ⌘+ five times in a small window: everything is one and a half times as large, and the
# window grows to have room for it (its size is told in the enlarged points). ⌘0 puts
# the zoom back; the window stays as large as it has become.
ui 'resize 800 500' 'wait 400' 'dump z0.json' \
   'key Plus cmd' 'key Plus cmd' 'key Plus cmd' 'key Plus cmd' 'key Plus cmd' 'wait 900' 'dump z1.json' \
   'key 0 cmd' 'wait 900' 'dump z2.json' 'resize 1180 760' 'wait 500' 'dump z3.json'
check z0.json 'd["zoom"] == 1.0 and d["window_size"] == [800.0, 500.0]' "a small window at its own size"
check z1.json 'abs(d["zoom"] - 1.5) < 0.01 and d["window_size"][0] >= 759 and d["window_size"][1] >= 479' "zoomed in, the window has grown to have room"
check z2.json 'd["zoom"] == 1.0 and d["window_size"][0] >= 1139 and d["window_size"][1] >= 719' "…and stays that large when the zoom is put back"
check z3.json 'd["window_size"] == [1180.0, 760.0] and d["nav"] == "Songs"' "the window as it was, for the checks that follow"

echo "== modes"
ui "click $SHUFFLE" 'wait 400' 'dump m1.json' "click $SHUFFLE" 'wait 400' 'dump m2.json' "click $REPEAT" 'wait 300' 'dump m3.json' "click $REPEAT" 'wait 300' 'dump m4.json' "click $REPEAT" 'wait 300' 'dump m5.json'
check m1.json 'd["shuffle"] and d["queue_index"] == 0' "shuffle on keeps the current track first"
check m2.json 'not d["shuffle"] and d["queue"][:3] == d["first_rows"][:3]' "shuffle off restores the order"
check m3.json 'd["repeat"] == "All"' "repeat all"
check m4.json 'd["repeat"] == "One"' "repeat one"
check m5.json 'd["repeat"] == "Off"' "repeat off"

echo "== views"
ui 'click 60 129' 'wait 500' 'dump v1.json' 'click 60 159' 'wait 500' 'dump v2.json' \
   'click 60 189' 'wait 500' 'dump v3.json' 'click 400 131' 'wait 500' 'dump v4.json' \
   'click 60 219' 'wait 500' 'dump v5.json' 'click 400 161' 'wait 500' 'dump v6.json' 'click 60 99' 'wait 300'
check v1.json 'd["nav"] == "Albums" and d["rows"] == 7' "albums view"
check v2.json 'd["nav"] == "Artists" and d["rows"] >= 5' "artists view"
check v3.json 'd["nav"] == "Genres" and d["first_rows"] == ["Electronic", "Pop", "Rock", "가요"]' "genres view lists the genres of the tags"
check v4.json 'd["nav"].startswith("Genre(") and d["rows"] == 4' "a genre opens its songs"
check v5.json 'd["nav"] == "Composers" and d["first_rows"] == ["Nova Lane", "윤새벽"]' "composers view lists who wrote the songs"
check v6.json 'd["nav"].startswith("Composer(") and sorted(d["first_rows"]) == ["강변북로", "잠수교"]' "a composer opens the songs of that composer"

echo "== favourites and queue panel"
ui 'click 228 157' 'wait 300' 'click 60 249' 'wait 400' 'dump f1.json' 'click 60 99' 'wait 300' 'click 1118 20' 'wait 400' 'dump f2.json' 'click 1118 20' 'wait 300'
check f1.json 'd["nav"] == "Favorites" and d["rows"] == 1' "heart marks a favourite"
check f2.json 'd["right_panel"] == "Queue"' "queue panel opens"

same() { # same <dump-a> <dump-b> <keys,comma-separated> <description>
  python3 - "$PROFILE/$1" "$PROFILE/$2" "$3" "$4" <<'PY'
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
keys = sys.argv[3].split(",")
ok = all(a[k] == b[k] for k in keys)
print(("  ok   " if ok else "  FAIL ") + sys.argv[4])
if not ok:
    print("       before:", {k: a[k] for k in keys}); print("       after: ", {k: b[k] for k in keys})
    sys.exit(1)
PY
}
delta() { # delta <dump-a> <dump-b> <key> <expected difference> <description>
  python3 - "$PROFILE/$1" "$PROFILE/$2" "$3" "$4" "$5" <<'PY'
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
ok = b[sys.argv[3]] - a[sys.argv[3]] == int(sys.argv[4])
print(("  ok   " if ok else "  FAIL ") + sys.argv[5])
if not ok:
    print("       ", sys.argv[3], a[sys.argv[3]], "->", b[sys.argv[3]])
    sys.exit(1)
PY
}

echo "== keyboard in the song list"
ui 'click 400 93' 'wait 200' 'key ArrowDown' 'key ArrowDown shift' 'key ArrowDown shift' 'wait 200' 'dump k1.json' 'key ArrowUp shift' 'wait 200' 'dump k2.json' \
   'click 200 20' 'wait 200' 'text 이유' 'wait 300' 'click 400 93' 'wait 300' 'dump k3.json' 'click 200 20' 'wait 200' 'key Enter' 'wait 700' 'dump k4.json' \
   'key Escape' 'wait 200' 'click 200 20' 'wait 100' 'key Escape' 'wait 300'
check k1.json 'd["selected"] == 3' "Shift+Down extends the selection"
check k2.json 'd["selected"] == 2' "Shift+Up shrinks it again"
same k3.json k4.json current,queue_len,queue_index "Return in the search field does not start the selected song"

echo "== song menu and queue keys"
ui 'click 400 93' 'wait 400' 'dump s0.json' 'menu song_play_next' 'wait 500' 'dump s1.json' 'menu toggle_queue' 'wait 500' 'click 1000 140' 'wait 200' 'key ArrowDown' 'wait 200' 'dump s2.json' \
   'key Delete' 'wait 600' 'dump s3.json' 'menu toggle_queue' 'wait 300'
delta s0.json s1.json queue_len 1 "Song ▸ Play Next queues the selected song"
check s2.json 'd["key_pane"] == "Queue" and d["queue_selected"] == 1' "the queue takes the keys after a click in it"
delta s1.json s3.json queue_len -1 "Delete removes the selected queue item"
check s3.json 'd["rows"] == 20 and d["playlists"] == []' "…and nothing else"

echo "== songs like this one"
# Song ▸ Play Songs Like This: the song plays, and the rest of this small library
# comes after it, what goes with it best first.
ui 'click 400 93' 'wait 400' 'menu song_play_similar' 'wait 1500' 'dump sl.json' 'click 60 99' 'wait 300'
check sl.json 'd["state"] == "Playing" and d["queue_len"] == d["library_tracks"] and d["current"] == d["selected_titles"][0] == d["queue"][0]' "Play Songs Like This plays the song and queues what goes with it"

echo "== album play button"
ui 'click 60 129' 'wait 500' 'move 300 150' 'wait 200' 'click 348 184' 'wait 1200' 'dump al.json' 'click 60 99' 'wait 400'
check al.json 'd["nav"] == "Albums" and d["state"] == "Playing" and d["queue_len"] == 2' "the play button on a cover plays that album"

echo "== playlist, remove and undo"
ui 'click 400 93' 'wait 400' 'click 400 221 shift' 'wait 200' 'rclick 400 150' 'wait 400' 'click 460 270' 'wait 500' 'click 678 270' 'wait 500' 'key Enter' 'wait 700' 'dump pl1.json' \
   'click 400 132' 'wait 400' 'key Delete' 'wait 500' 'dump pl2.json' 'click 1103 664' 'wait 600' 'dump pl3.json' 'click 60 99' 'wait 300'
check pl1.json 'd["nav"].startswith("Playlist") and d["rows"] == 5 and d["playlists"][0][1] == 5' "a playlist is created from the selection"
same al.json pl1.json current,queue_len "Return in the name dialog does not start playback"
check pl2.json 'd["rows"] == 4 and d["toast_action"]' "Delete removes a row and offers Undo"
check pl3.json 'd["rows"] == 5 and not d["toast_action"]' "Undo puts it back"
same pl1.json pl3.json first_rows "…in the original order"

echo "== keys while a song's menu is open"
# A right-click on the second song opens its menu; the arrow keys are then the
# menu's: the selection, which the menu acts on, stays that song.
ui 'click 400 93' 'wait 300' 'rclick 400 132' 'wait 400' 'dump mn0.json' 'key ArrowDown' 'wait 300' \
   'key ArrowDown' 'wait 300' 'dump mn1.json' 'key Escape' 'wait 300' 'key Escape' 'wait 300'
check mn0.json 'd["selected_titles"] == [d["first_rows"][1]]' "a right-click selects the song its menu is of"
same mn0.json mn1.json selected_titles "…and the arrows move in the menu, not the selection under it"

echo "== the song info follows the song that plays"
# The song that plays, selected alone: when the next one comes (Controls ▸ Next, by its
# key), the selection and the info go on with it. Another song selected, or several:
# they stay. The song asked for with Song Info goes on too. In Favorites (one song, the
# third, given its heart above) the selection is let go when the next song is not in
# the list, and the info shows what plays. (`info_title`: what the panel shows.)
ui 'dclick 400 93' 'wait 1200' 'dump if1.json' 'menukey 124 cmd' 'wait 900' 'dump if2.json' \
   'key ArrowDown' 'key ArrowDown' 'wait 300' 'menukey 124 cmd' 'wait 900' 'dump if3.json' \
   'menukey 124 cmd' 'wait 900' 'key ArrowDown shift' 'wait 300' 'menukey 124 cmd' 'wait 900' 'dump if4.json' \
   'menu song_info' 'wait 500' 'menukey 124 cmd' 'wait 900' 'dump if5.json' 'menu toggle_info' 'wait 300' \
   'dclick 400 125' 'wait 1200' 'menukey 124 cmd' 'wait 900' 'click 60 249' 'wait 500' 'key ArrowDown' 'wait 300' 'dump if6.json' \
   'menukey 124 cmd' 'wait 900' 'dump if7.json' 'click 60 99' 'wait 400'
check if1.json 'd["current"] == d["first_rows"][0] and d["selected_titles"] == [d["current"]] and d["info_title"] == d["current"]' "a double-click plays the song it selects, and the info shows it"
check if2.json 'd["current"] == d["first_rows"][1] and d["selected_titles"] == [d["current"]] and d["info_title"] == d["current"]' "…the next song: the selection and the info go on to it"
check if3.json 'd["current"] == d["first_rows"][2] and d["selected_titles"] == [d["first_rows"][3]] and d["info_title"] == d["first_rows"][3]' "another song selected: it and the info stay"
check if4.json 'd["current"] == d["first_rows"][4] and d["selected"] == 2 and d["info_title"] == d["first_rows"][3]' "several songs selected, the one that played among them: they stay"
check if5.json 'd["right_panel"] == "Info" and d["current"] == d["first_rows"][5] and d["info_title"] == d["current"] and d["selected"] == 2' "Song Info on the song that plays: it goes on to the next one"
check if6.json 'd["nav"] == "Favorites" and d["rows"] == 1 and d["selected_titles"] == [d["current"]]' "in Favorites, its one song is selected while it plays"
check if7.json 'd["nav"] == "Favorites" and d["selected"] == 0 and d["info_title"] == d["current"] and d["current"] != d["first_rows"][0]' "…the next song is not in the list: nothing is selected, and the info shows what plays"
# A song's menu is open when the next song comes: the selection waits for the menu
# (which acts on what it was opened with), and Song Info asked for meanwhile (here by
# the menu bar's command, as its key would) then shows the song it was asked for, not
# the one that plays by then. Once the menu is shut, the selection moves on.
ui 'dclick 400 93' 'wait 1200' 'rclick 400 93' 'wait 400' 'menukey 124 cmd' 'wait 900' 'dump im1.json' \
   'menu song_info' 'wait 500' 'key Escape' 'wait 600' 'dump im2.json' 'menu toggle_info' 'wait 300'
check im1.json 'd["current"] == d["first_rows"][1] and d["selected_titles"] == [d["first_rows"][0]]' "a song's menu is open when the next song comes: the selection waits"
check im2.json 'd["info_title"] == d["first_rows"][0] and d["selected_titles"] == [d["first_rows"][1]]' "…Song Info asked for meanwhile shows that song, and the selection moves on once the menu is shut"

echo "== find behind a dialog"
# Edit ▸ Find while the new playlist's name is being typed: the keyboard stays in
# the dialog (it once went to the search field behind it, with what was typed).
ui 'menu new_playlist' 'wait 500' 'menu find' 'wait 300' 'text xy' 'wait 300' 'dump fb1.json' \
   'key Escape' 'wait 400' 'dump fb2.json'
check fb1.json 'd["dialog_open"] and d["query"] == ""' "Find does not take the keyboard from a dialog"
check fb2.json 'not d["dialog_open"] and d["query"] == ""' "…and Escape closes the dialog"

echo "== mute"
# 0.01 on the volume slider is far below audibility (cubic curve), so this stays silent.
ui 'volume 0.01' 'wait 300' 'menu toggle_mute' 'wait 300' 'dump mu1.json' 'menu toggle_mute' 'wait 300' 'dump mu2.json' 'volume 0' 'wait 200'
check mu1.json 'd["volume"] == 0' "mute"
check mu2.json 'abs(d["volume"] - 0.01) < 1e-6' "un-mute returns to the previous level"

check2() { # check2 <dump-a> <dump-b> <python expression over a and b> <description>
  python3 - "$PROFILE/$1" "$PROFILE/$2" "$3" "$4" <<'PY'
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
ok = bool(eval(sys.argv[3], {"a": a, "b": b}))
print(("  ok   " if ok else "  FAIL ") + sys.argv[4])
if not ok:
    keys = ("nav", "first_rows", "playlists", "queue_len", "selected_titles")
    print("       before:", {k: a[k] for k in keys}); print("       after: ", {k: b[k] for k in keys})
    sys.exit(1)
PY
}

echo "== type-ahead, remaining time, drag and drop"
ui 'click 60 99' 'wait 400' 'click 400 93' 'wait 300' 'text here' 'wait 300' 'dump ta.json' 'wait 1200' \
   'click 810 743' 'wait 400' 'dump rt1.json' 'click 810 743' 'wait 400' 'dump rt2.json' \
   'dump dd0.json' 'drag 400 125 100 429' 'wait 700' 'dump dd1.json' 'drag 400 157 1118 20' 'wait 600' 'dump dd2.json' \
   'click 100 429' 'wait 500' 'dump dd3.json' 'drag 400 132 400 175' 'wait 700' 'dump dd4.json' \
   'menu playlist_rename' 'wait 600' 'key A cmd' 'text 드라이브' 'wait 200' 'key Enter' 'wait 600' 'dump pm1.json' \
   'menu playlist_delete' 'wait 500' 'dump pm2.json' 'key Escape' 'wait 400' 'dump pm3.json' 'click 60 99' 'wait 300'
check ta.json 'd["selected_titles"] == ["Here Comes the Sun"]' "typing letters jumps to the song"
check rt1.json 'd["show_remaining_time"]' "clicking the time label shows the time left"
check rt2.json 'not d["show_remaining_time"]' "…and back"
check2 dd0.json dd1.json 'b["playlists"][0][1] == a["playlists"][0][1] + 1 and "toast" in b and b["toast"]' "a song dragged onto a playlist is added to it"
check2 dd1.json dd2.json 'b["queue_len"] == a["queue_len"] + 1' "a song dragged onto the queue button is queued"
check2 dd3.json dd4.json 'b["first_rows"][:2] == a["first_rows"][1::-1] and b["first_rows"][2:] == a["first_rows"][2:]' "dragging a row inside a playlist reorders it"
check pm1.json 'd["playlists"][0][0] == "드라이브"' "File ▸ Rename Playlist renames the open playlist"
check pm2.json 'd["dialog_open"]' "File ▸ Delete Playlist asks first"
check pm3.json 'not d["dialog_open"] and len(d["playlists"]) == 1' "…and Escape keeps the playlist"

echo "== settings"
# Tab and control centres for the 620-point settings window in a 1180x760 window (Korean).
# On the Playback tab only the memory playback switch is flipped: the other output
# options reconfigure the real output device. It and volume leveling are below the fold.
# (434 points down: the device card with its two rows and the explanations under it lie
# above. A row more there is 55 points, a line of explanation 13.)
ui 'click 1081 20' 'wait 600' 'dump se1.json' 'click 510 176' 'wait 500' 'scroll 590 400 -434' 'wait 500' 'click 846 315' 'wait 400' 'dump se2a.json' \
   'click 846 315' 'wait 400' 'dump se2b.json' 'click 758 510' 'wait 500' 'dump se2.json' \
   'click 703 510' 'wait 400' 'click 332 176' 'wait 500' 'click 845 448' 'wait 500' 'dump se3.json' 'click 845 448' 'wait 400' \
   'click 590 176' 'wait 400' 'dump se4.json' 'key Escape' 'wait 400' 'dump se5.json' \
   'menu user_guide' 'wait 500' 'dump se7.json' 'key Escape' 'wait 400' 'dump se8.json' \
   'click 1081 20' 'wait 500' 'click 100 600' 'wait 400' 'dump se6.json'
check se1.json 'd["settings_open"]' "the gear opens Settings"
check se2a.json 'd["settings_tab"] == "Playback" and d["output_options"] == {"match_sample_rate": False, "exclusive": False, "memory_playback": True, "upsample": False, "filter": "Sharp"}' "Playback tab: the memory playback switch"
check se2b.json 'not d["output_options"]["memory_playback"]' "…and off again"
check se2.json 'd["settings_tab"] == "Playback" and d["replaygain"].startswith("Track")' "Playback tab: volume leveling mode"
check se3.json 'd["settings_tab"] == "General" and d["show_format_column"]' "General tab: the Format column switch"
check se4.json 'd["settings_tab"] == "Shortcuts"' "Shortcuts tab"
check se5.json 'not d["settings_open"]' "Escape closes Settings"
check se7.json 'd["guide_open"] and not d["settings_open"]' "Help ▸ User Guide opens the guide inside the app"
check se8.json 'not d["guide_open"] and d["nav"] == "Songs"' "Escape closes the guide"
check se6.json 'not d["settings_open"] and d["nav"] == "Songs"' "a click outside closes it without acting on what is behind"

echo "== return on a delete button"
# Settings ▸ Library: Tab walks to the music folder's trash button (a 28-point square at
# the right end of its row, below the tabs: the close button above them is a square
# too); Return there asks first, as a click does, and does not also answer the question
# it asks (it once removed the folder at once). The first Tab stays in the sheet: the
# dimmed window around it is no stop of its own.
ui 'click 1081 20' 'wait 600' 'click 421 176' 'wait 600' 'key Tab' 'wait 150' 'dump ft0.json'
check ft0.json 'd["focus_rect"] and d["focus_rect"][2] - d["focus_rect"][0] < 600' "the first Tab in Settings is in the sheet"
trash=""
for i in $(seq 2 30); do
  ui 'key Tab' 'wait 150' "dump ft.json"
  if python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); r=d.get("focus_rect"); sys.exit(0 if r and 27 <= r[2]-r[0] <= 29 and 27 <= r[3]-r[1] <= 29 and r[1] > 200 and r[0] > 830 and d["settings_tab"] == "Library" else 1)' "$PROFILE/ft.json"; then
    trash=$i; break
  fi
done
ui 'key Enter' 'wait 500' 'dump fd1.json' 'key Escape' 'wait 400' 'dump fd2.json' 'key Escape' 'wait 400' 'dump fd3.json'
check ft.json "$( [ -n "$trash" ] && echo True || echo False )" "…Tab reaches the folder's trash button (after $trash presses)"
check fd1.json 'd["dialog_open"] and d["library_tracks"] == 20' "…Return on it asks first and removes nothing"
check fd2.json 'not d["dialog_open"] and d["library_tracks"] == 20 and d["settings_open"]' "…Escape keeps the folder"
check fd3.json 'not d["settings_open"]' "…and closes Settings"

echo "== listen again"
# The four lists behind "Listen Again": what was played, what came in, what is played
# most, what has not been heard for long (nothing yet in a library this new).
ui 'click 60 279' 'wait 500' 'dump la0.json' 'click 328 105' 'wait 500' 'dump la1.json' \
   'click 503 105' 'wait 500' 'dump la2.json' 'click 255 105' 'wait 400' 'dump la3.json' 'click 60 99' 'wait 400' 'dump la4.json'
check la0.json 'd["nav"] == "Recent" and d["rediscover"] == "Played" and d["rows"] > 0' "Listen Again opens on what was played"
check la1.json 'd["rediscover"] == "Added" and d["rows"] == 20' "…Recently Added lists the whole new library"
check la2.json 'd["rediscover"] == "Forgotten" and d["rows"] == 0' "…Not Heard Lately is empty in a library this new"
check la3.json 'd["rediscover"] == "Played" and d["rows"] > 0' "…and back"
check la4.json 'd["nav"] == "Songs" and d["rows"] == 20' "back to all songs"

echo "== equalizer, crossfeed, radio"
# The Playback tab: scrolled to its end for the radio switch, and 490 points back up from
# there for the equalizer row and the crossfeed strengths (the headphone card's second row
# and the correction card lie between: when one of them gains a row, 55 points, or an
# explanation under them gains or loses a line, 13 points, this number moves with it).
# The switch of the virtual speakers is the row under the crossfeed's: while it is on, the
# crossfeed cannot be set.
# Then the equalizer sheet: preset list, on/off switch, reset.
ui 'click 1081 20' 'wait 600' 'click 510 176' 'wait 500' 'scroll 590 400 -4000' 'wait 500' 'scroll 590 400 490' 'wait 500' \
   'click 779 413' 'wait 400' 'dump sh1.json' 'click 671 413' 'wait 300' \
   'click 846 469' 'wait 600' 'dump sh1b.json' 'click 779 413' 'wait 400' 'dump sh1c.json' 'click 846 469' 'wait 600' 'dump sh1d.json' \
   'scroll 590 400 -4000' 'wait 500' 'click 846 526' 'wait 400' 'dump sh2.json' \
   'click 846 526' 'wait 400' 'dump sh3.json' 'scroll 590 400 490' 'wait 500' 'click 843 301' 'wait 600' 'dump sh4.json' \
   'click 435 183' 'wait 500' 'click 342 435' 'wait 500' 'dump sh5.json' 'click 855 133' 'wait 400' 'dump sh6.json' \
   'click 883 183' 'wait 400' 'dump sh7.json' 'key Escape' 'wait 400' 'dump sh8.json'
check sh1.json 'd["crossfeed"] == "Medium"' "Playback tab: headphone crossfeed strength"
check sh1b.json 'd["spatial"]["on"] and d["spatial"]["applied"] and d["crossfeed"] == "Off"' "…the switch of the virtual speakers"
check sh1c.json 'd["spatial"]["on"] and d["crossfeed"] == "Off"' "…while they are on, the crossfeed cannot be set"
check sh1d.json 'not d["spatial"]["on"] and not d["spatial"]["applied"]' "…and off again"
check sh2.json 'd["crossfeed"] == "Off" and d["radio"]' "…off again; the radio switch"
check sh3.json 'not d["radio"]' "…and off again"
check sh4.json 'd["eq_open"] and not d["settings_open"]' "the equalizer row opens the equalizer"
check sh5.json 'd["eq"]["preset"] == "rock" and d["eq"]["active"] and d["eq"]["player_gains_db"][0] == 4.5' "choosing a preset sets the bands and switches the equalizer on"
check sh6.json 'not d["eq"]["active"] and d["eq"]["preset"] == "rock"' "the switch turns it off and keeps the values"
check sh7.json 'd["eq"]["preset"] == "flat" and not d["eq"]["active"]' "Reset returns every band to 0 dB"
check sh8.json 'not d["eq_open"] and d["nav"] == "Songs"' "Escape closes the equalizer"

echo "== sound settings of an output device's own"
# Settings ▸ Playback: the switch in the second row of the device card gives the device
# the sound goes to sound settings of its own (a copy of those in force); what is set
# from then on is that device's alone, and switched off, the device plays with the
# shared settings again. A song plays meanwhile: the output line tells whose settings
# they are once a device has its own. (The tab is where the steps before left it:
# scrolled back to its top first.)
ui 'dump ds.json'
ds_was=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["state"])' "$PROFILE/ds.json")
[ "$ds_was" = Playing ] || ui 'key Space' 'wait 900'
ui 'dump ds0.json' \
   'click 1081 20' 'wait 600' 'click 510 176' 'wait 500' 'scroll 590 400 4000' 'wait 500' 'click 846 336' 'wait 600' 'dump ds1.json' \
   'menu crossfeed Medium' 'wait 500' 'dump ds2.json' 'click 846 336' 'wait 700' 'dump ds3.json' \
   'key Escape' 'wait 400' 'dump ds4.json'
check ds0.json 'd["state"] == "Playing" and not d["device_sound"]["own"] and d["device_sound"]["shown"] is None and d["device_sound"]["device"]' "no device has sound settings of its own, and nothing is said of it"
check ds1.json 'd["device_sound"]["own"] and d["device_sound"]["with_own"] == [d["device_sound"]["device"]] and d["crossfeed"] == "Off"' "Playback tab: the switch gives the output device sound settings of its own, a copy of those in force"
check ds1.json 'd["state"] != "Playing" or "전용 설정" in (d["device_sound"]["output"] or "")' "…the output line says that they are its own"
check ds2.json 'd["crossfeed"] == "Medium" and d["device_sound"]["own"]' "…what is set now is set for this device"
check ds3.json 'not d["device_sound"]["own"] and d["device_sound"]["with_own"] == [] and d["crossfeed"] == "Off"' "…switched off, the device plays with the shared settings again"
check ds4.json 'not d["settings_open"] and d["device_sound"]["shown"] is None' "…and nothing is left of it"
# With a second output device (ONEUM_SMOKE_OUTPUT: a part of its name; nothing is heard,
# the volume is 0): the settings stay with their device when the sound moves.
if [ -n "${ONEUM_SMOKE_OUTPUT:-}" ]; then
  ui 'menu device_sound own' 'wait 300' 'menu crossfeed Medium' 'wait 500' 'dump dv1.json' \
     "menu output_device $ONEUM_SMOKE_OUTPUT" 'wait 3000' 'dump dv2.json' \
     'menu crossfeed Light' 'wait 500' 'menu output_device default' 'wait 3000' 'dump dv3.json' \
     "menu output_device $ONEUM_SMOKE_OUTPUT" 'wait 3000' 'dump dv4.json' \
     'menu output_device default' 'wait 3000' 'menu device_sound shared' 'wait 700' 'dump dv5.json' \
     'menu crossfeed Off' 'wait 500' 'dump dv6.json'
  check dv1.json 'd["device_sound"]["own"] and d["crossfeed"] == "Medium"' "a device with its own settings…"
  check2 dv1.json dv2.json 'b["device_sound"]["device"] != a["device_sound"]["device"] and b["device_sound"]["device"] == b["device_sound"]["player_device"] and not b["device_sound"]["own"] and b["crossfeed"] == "Off" and b["state"] == "Playing"' "…another output device plays with the shared settings, the song goes on"
  check dv2.json '"공통 설정" in (d["device_sound"]["output"] or "")' "…the output line says that they are the shared ones"
  check2 dv1.json dv3.json 'b["device_sound"]["device"] == a["device_sound"]["device"] and b["device_sound"]["own"] and b["crossfeed"] == "Medium"' "…back on the first device, its own settings are in force again"
  check dv4.json 'd["crossfeed"] == "Light" and not d["device_sound"]["own"]' "…and what was set through the other device stayed with the shared settings"
  check dv5.json 'not d["device_sound"]["own"] and d["device_sound"]["with_own"] == [] and d["crossfeed"] == "Light"' "…given up, the first device has the shared settings too"
  check dv6.json 'd["crossfeed"] == "Off" and d["state"] == "Playing"' "(the crossfeed off again)"
else
  echo "  skip  the move between two output devices (ONEUM_SMOKE_OUTPUT names no second device)"
fi
[ "$ds_was" = Playing ] || ui 'key Space' 'wait 500'
ui 'dump ds5.json'
check ds5.json "d[\"state\"] == \"$ds_was\"" "(playing or paused as before)"

echo "== list columns, a search kept as a smart playlist"
# The column menu opens on a right-click on a column title; it stays open until Escape.
# The + in the search field appears while All Songs is being searched.
ui 'rclick 256 62' 'wait 400' 'click 292 100' 'wait 300' 'click 292 160' 'wait 300' 'key Escape' 'wait 300' 'dump co1.json' \
   'rclick 256 62' 'wait 400' 'click 292 100' 'wait 300' 'click 292 160' 'wait 300' 'key Escape' 'wait 300' 'dump co2.json' \
   'click 200 20' 'wait 200' 'click 200 20' 'text year:2019-2020' 'wait 400' 'click 365 24' 'wait 500' \
   'key a cmd' 'text Late' 'key Enter' 'wait 600' 'dump sm1.json' \
   'click 60 99' 'wait 300' 'click 200 20' 'wait 100' 'key Escape' 'wait 300' 'dump sm2.json'
check co1.json 'd["columns"]["year"] and d["columns"]["plays"] and not d["columns"]["genre"]' "the column menu switches the year and play count columns on"
check co2.json 'not d["columns"]["year"] and not d["columns"]["plays"]' "…and off again"
check sm1.json 'd["nav"] == "Smart(\"Late\")" and d["rows"] == 4 and d["smart_playlists"] == [["Late", "year:2019-2020"]]' "a search is kept as a smart playlist and opens with its songs"
check sm2.json 'd["nav"] == "Songs" and d["rows"] == 20 and d["query"] == ""' "back to all songs"
# A search that is longer than one that is kept (300 characters) is not cut to fit:
# cut, it would lose the "limit:1" at its end and the list would hold other songs
# than the search showed. It stays in the field, and its length is told.
LONG="$(printf 'year:1900-2100 %.0s' $(seq 1 21))limit:1"
ui 'click 200 20' 'wait 200' "text $LONG" 'wait 500' 'dump sl1.json' \
   'click 365 24' 'wait 500' 'dump sl2.json' \
   'click 200 20' 'wait 100' 'key Escape' 'wait 300' 'dump sl3.json'
check sl1.json 'len(d["query"]) == 322 and d["rows"] == 1' "a search of 322 characters that ends with \"limit:1\" shows one song"
check sl2.json 'not d["dialog_open"] and "322 / 300" in (d["toast"] or "") and len(d["query"]) == 322 and d["rows"] == 1' "…its + does not ask for a name: the length is told and the search stays as it was typed"
check sl3.json 'd["query"] == "" and d["rows"] == 20 and d["smart_playlists"] == [["Late", "year:2019-2020"]]' "…and nothing was kept"

echo "== headphone correction"
# A correction file as AutoEq writes them, and one with a filter type that is not
# implemented: the first is imported and applied, the second is refused as a whole.
printf 'Preamp: -6.2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\nFilter 2: ON PK Fc 2900 Hz Gain 4.1 dB Q 2.10\n' > "$WORK/Test Phones ParametricEQ.txt"
printf 'Filter 1: ON LP Fc 100 Hz\n' > "$WORK/unsupported.txt"
ui "menu correction_import $WORK/unsupported.txt" 'wait 300' 'dump hc0.json' \
   "menu correction_import $WORK/Test Phones ParametricEQ.txt" 'wait 500' 'dump hc1.json' \
   'menu correction_off' 'wait 400' 'dump hc2.json' \
   'menu correction_select Sennheiser HD 800 S' 'wait 400' 'dump hc3.json' \
   'menu correction_select No Such Headphones' 'wait 300' 'dump hc4.json' \
   'menu correction_values' 'wait 300' 'dump hv1.json' \
   'menu correction_off' 'wait 300' 'dump hc5.json' 'menu correction_values' 'wait 200'
check hc0.json 'd["correction"] == {"selected": None, "applied": None, "profiles": [], "builtin": 36}' "a file with a filter that is not supported is not imported"
check hc1.json 'd["correction"] == {"selected": "Test Phones", "applied": "Test Phones", "profiles": [["Test Phones", 2]], "builtin": 36}' "a correction file is imported, named after the file, and applied"
check hc2.json 'd["correction"]["applied"] is None and d["correction"]["profiles"] == [["Test Phones", 2]]' "…and can be switched off, the profile kept"
check hc3.json 'd["correction"]["selected"] == "Sennheiser HD 800 S" and d["correction"]["applied"] == "Sennheiser HD 800 S" and d["correction"]["profiles"] == [["Test Phones", 2]]' "a built-in headphone profile is applied without being copied into the settings"
check hc4.json 'd["correction"]["applied"] == "Sennheiser HD 800 S"' "a name that is no profile changes nothing"
# The values of a profile that comes with the app can be read (AutoEq's for this
# headphone: ten bands, the first a low shelf at 105 Hz).
check hv1.json 'd["correction_values"]["name"] == "Sennheiser HD 800 S" and d["correction_values"]["preamp"] == "-6.2 dB" and len(d["correction_values"]["bands"]) == 10 and d["correction_values"]["bands"][0][1:] == ["105 Hz", "+6.6 dB", "0.70"]' "the values of the chosen profile can be shown: preamp and bands as the profile has them"
check hc5.json 'd["correction"]["applied"] is None and d["correction_values"] is None' "…and the built-in profile can be switched off (no values are shown then)"
# A profile made on screen: begun anew (one flat band), two bands added (what is edited
# is what is heard), kept among the user's own when saved; one that is given up leaves
# the saved one selected.
ui 'menu correction_edit_new' 'wait 300' 'menu correction_edit_band 105 -4.5 0.7' 'menu correction_edit_band 3200 5 2.5' 'wait 400' 'dump he1.json' \
   'menu correction_edit_save' 'wait 400' 'dump he2.json' 'menu correction_edit_new' 'wait 300' 'dump he3.json' \
   'menu correction_edit_cancel' 'wait 300' 'dump he4.json' 'menu correction_off' 'wait 300'
check he1.json 'd["correction_editing"][1] == 3 and d["correction"]["applied"] == d["correction_editing"][0]' "a correction profile is made on screen, and heard while it is edited"
check he2.json 'd["correction_editing"] is None and d["correction"]["profiles"][-1][1] == 3 and d["correction"]["selected"] == d["correction"]["profiles"][-1][0] == d["correction"]["applied"]' "saved, it is one of the user's own profiles, selected and applied"
check he3.json 'd["correction_editing"][1] == 1 and len(d["correction"]["profiles"]) == 2' "another is begun…"
check he4.json 'd["correction_editing"] is None and len(d["correction"]["profiles"]) == 2 and d["correction"]["profiles"][-1][1] == 3 and d["correction"]["selected"] == d["correction"]["profiles"][-1][0]' "…and given up: the saved one is as it was, and selected again"
# Another sound setting that is changed meanwhile leaves what is edited to be heard.
ui 'menu correction_edit_new' 'wait 300' 'menu correction_edit_band 105 -4.5 0.7' 'wait 300' 'menu crossfeed Medium' 'wait 400' 'dump hs1.json' \
   'menu correction_edit_cancel' 'wait 300' 'menu crossfeed Off' 'wait 300' 'dump hs2.json'
check hs1.json 'd["crossfeed"] == "Medium" and d["correction_editing"] is not None and d["correction"]["applied"] == d["correction_editing"][0]' "crossfeed changed while a correction is edited: the edited one is still heard"
check hs2.json 'd["crossfeed"] == "Off" and d["correction"]["applied"] == d["correction"]["selected"]' "…and the saved one again once the edit is given up"
# Settings does not close under an edit that is not saved (Escape, a click beside the
# sheet): closing ends the edit, and a stray key must not cost the bands that were set.
ui 'menu settings' 'wait 500' 'menu correction_edit_new' 'wait 300' 'key Escape' 'wait 300' 'click 100 600' 'wait 300' 'dump hx1.json' \
   'menu correction_edit_cancel' 'wait 300' 'key Escape' 'wait 400' 'dump hx2.json'
check hx1.json 'd["settings_open"] and d["correction_editing"] is not None' "Escape and a click outside leave Settings open while a correction is being made"
check hx2.json 'not d["settings_open"] and d["correction_editing"] is None' "…and Escape closes it once the edit is given up"

echo "== loudness of untagged songs"
# 18 of the 20 songs have no ReplayGain tags. Measured values are forgotten again right
# away: the VU check below relies on the tone being played as it is.
ui 'menu loudness_start' 'wait 300'
i=0
while :; do
  ui 'wait 500' 'dump lo1.json'
  python3 -c "import json,sys; sys.exit(1 if json.load(open(sys.argv[1]))['loudness']['running'] else 0)" "$PROFILE/lo1.json" && break
  i=$((i + 1)); [ $i -lt 240 ] || break
done
ui 'menu loudness_forget' 'wait 500' 'dump lo2.json'
check lo1.json 'd["loudness"] == {"running": False, "total": 18, "done": 18, "failed": 0, "measured": 18, "waiting": 0}' "the songs without leveling tags are measured"
check lo2.json 'd["loudness"]["measured"] == 0 and d["loudness"]["waiting"] == 18' "…and what was measured can be forgotten"

echo "== a media server of the network"
# A stand-in for a DLNA server shows the test library from this computer. The app is
# given its address: nothing is asked of the real network.
python3 scripts/dev/fake-dlna.py "$MUSIC" > "$WORK/dlna.out" 2>&1 &
DLNA_PID=$!
i=0
until grep -q '^listening ' "$WORK/dlna.out" 2>/dev/null; do
  sleep 0.2; i=$((i + 1))
  [ $i -lt 50 ] || { echo "the stand-in media server did not start" >&2; exit 1; }
done
DLNA=$(sed -n 's/^listening //p' "$WORK/dlna.out")
entry() { # entry <dump-file> <title>: the place of that entry in the open folder
  python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["network"]["titles"].index(sys.argv[2]))' "$PROFILE/$1" "$2"
}
ui 'dump n0.json' "net add $DLNA" 'wait 2000' 'dump n1.json'
SONGS=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["library_tracks"])' "$PROFILE/n0.json")
check n1.json 'd["network"]["server"] == "OnEum test server" and d["network"]["entries"] == 7 and d["network"]["folders"] == 5' "a media server added by its address opens: 5 folders and 2 songs"
check n1.json 'd["network"]["saved"] == ["OnEum test server"]' "and is kept in the list of servers"
ui "net open $(entry n1.json 아이유)" 'wait 1200' 'dump n2.json' 'net open 0' 'wait 1200' 'dump n3.json'
check n2.json 'd["network"]["depth"] == 1 and d["network"]["titles"] == ["꽃갈피"]' "a folder of the server opens"
check n3.json 'd["network"]["depth"] == 2 and d["network"]["playable"] == 4' "the album in it has 4 songs that can be played"
ui 'net open 1' 'wait 3000' 'dump n4.json' 'wait 1500' 'dump n5.json' 'menu seek_forward' 'wait 600' 'dump n6.json'
check n4.json 'd["state"] == "Playing" and d["current"] == "02 꽃" and d["queue_len"] == 4 and d["queue_index"] == 1' "a song of the server plays, with its folder as the queue"
check n4.json 'd["current_path"].startswith("http://127.0.0.1:")' "read from the server's address"
check n5.json 'd["position_ms"] > 3500 and d["underruns"] == 0' "the music goes on without a break in the sound"
check n6.json 'd["position_ms"] > 8500 and d["state"] == "Playing"' "skipping ahead works in it"
check n6.json "d[\"library_tracks\"] == $SONGS" "the server's songs are not put into the library"
ui 'net up' 'wait 500' 'net up' 'wait 500' 'net up' 'wait 300' 'net forget 0' 'wait 300' 'dump n7.json'
check n7.json 'd["network"]["server"] is None and d["network"]["saved"] == []' "back out of the server, and it can be taken off the list"
kill "$DLNA_PID" 2>/dev/null || true
DLNA_PID=

echo "== a network folder (WebDAV)"
webdav_checks 127.0.0.1 127.0.0.1
# The password is in the system's store for passwords (in this run: in memory) and
# nowhere among the app's files; the folders themselves were written to the settings.
ui 'wait 2500' 'dump w10.json'
if grep -rq "smoke-test-word" "$PROFILE/data" "$PROFILE/logs" "$PROFILE/cache" 2>/dev/null; then
  echo "  FAIL the password of a network folder is in one of the app's files"; exit 1
else echo "  ok   the password is in none of the app's files (settings, database, log)"
fi
# The keychain of this Mac, tried with a password made for the purpose. It may be
# locked or ask the person at the machine: that is told, and is no failure of the app.
python3 - "$PROFILE/w9.json" <<'PY'
import json, sys
tried = json.load(open(sys.argv[1]))["network"]["secret_selftest"] or "not tried"
print(("  ok   " if tried.startswith("ok") else "  note ") + "the keychain keeps, gives back, replaces and forgets a password: " + tried)
PY

echo "== lyrics from the internet"
# A song of the library whose file has no lyrics, with Song Info open on it. (The
# panel is put away as after the stars: through the queue button.)
ui "open $MUSIC/아이유/꽃갈피/03 사랑이 지나가면.flac" 'wait 1500' 'menu song_info' 'wait 800'
lyrics_checks 127.0.0.1 127.0.0.1 "$PROFILE"
room_file "$WORK/room.wav"
room_checks "$WORK/room.wav"
speakers_checks
ui 'click 1118 20' 'wait 300' 'click 1118 20' 'wait 400' 'dump ly9.json'
check ly9.json 'd["right_panel"] != "Info" and not d["lyrics"]["online"]' "the panel is put away, and lyrics from the internet are off again"
if grep -rq "사랑이 지나가면" "$PROFILE/cache/lyrics" 2>/dev/null && ! ls "$PROFILE/cache/lyrics" | grep -q "사랑"; then
  echo "  ok   what was found is kept in the cache folder, under a name that is not the song's"
else echo "  FAIL the lyrics that were found are not kept as they should be"; ls -la "$PROFILE/cache/lyrics" 2>&1 | head -5; exit 1
fi

echo "== hidden window"
ui 'hide' 'wait 800' "open $MUSIC/tone_48k.flac" 'wait 1500' 'dump h1.json' 'activate' 'wait 700' 'dump h2.json' \
   'wait 700' 'dump h3.json'
check h1.json 'not d["window_visible"] and d["state"] == "Playing" and d["queue_len"] == 1' "a file opened while the window is hidden plays"
check h2.json 'd["window_visible"]' "the window comes back"
# macOS does not report a window as visible again while the screen is locked, and a window
# that is not visible is not painted: everything after this point needs an unlocked screen.
python3 - "$PROFILE/h2.json" "$PROFILE/h3.json" <<'PY'
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
ok = b["perf"]["frames"] > a["perf"]["frames"]
print(("  ok   " if ok else "  FAIL ") + "…and is painted again")
if not ok:
    print("       no frame was drawn after the window came back: is the screen locked or asleep?")
    sys.exit(1)
PY
# The window closed while a song of the song list plays: when the next one comes, a
# command of the Song menu (Favorite) is for the song that plays, as nothing else is
# shown; and the selection is on that song when the window is back. (Here, with the
# window's coming back: it needs an unlocked screen too.) The tone plays again after.
ui 'click 60 99' 'wait 400' 'dclick 400 93' 'wait 1200' 'hide' 'wait 600' 'menukey 124 cmd' 'wait 1200' \
   'menu song_toggle_favorite' 'wait 600' 'dump ih1.json' 'activate' 'wait 900' 'dump ih2.json' \
   'menu song_toggle_favorite' 'wait 600' 'dump ih3.json' "open $MUSIC/tone_48k.flac" 'wait 1500'
check ih1.json 'd["current"] == d["first_rows"][1] and d["current_favorite"] is True' "the window closed, the next song comes: Song ▸ Favorite gives the song that plays its heart"
check ih2.json 'd["selected_titles"] == [d["current"]]' "…and with the window back, the selection is on it"
check ih3.json 'd["current_favorite"] is False' "…(and its heart is taken away again)"

echo "== VU meter"
# tone_48k.flac is a sine peaking at -15 dBFS (ffmpeg's mono-to-stereo up-mix takes 3 dB off
# the -12 dBFS tone), i.e. -7 VU. The app volume is 0 all along: the meter shows the music,
# not the volume.
ui 'menu toggle_meter' 'wait 1500' 'dump m1.json' 'key Space' 'wait 1500' 'dump m2.json' \
   'key Space' 'wait 500' 'menu toggle_meter' 'wait 300' 'dump m3.json'
check m1.json 'd["meter_visible"] and d["volume"] == 0 and all(v is not None and abs(v + 7.0) < 0.5 for v in d["meter"]["vu"])' "the VU meter reads -7 VU for a -15 dBFS tone, at volume 0"
check m1.json 'd["spectrum_peak_hz"] is not None and 0.8 < d["spectrum_peak_hz"] / 880.0 < 1.25' "the spectrum display peaks at the tone's 880 Hz"
check m2.json 'd["state"] == "Paused" and max(d["meter"]["position"]) < 0.01' "paused: the needles fall back to rest"
check m3.json 'not d["meter_visible"] and d["state"] == "Playing"' "the meter deck closes again"

echo "== file check, pins, folders, statistics"
ui 'menu check_start' 'wait 2000' 'dump fc1.json'
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
  python3 -c 'import json,sys; sys.exit(0 if not json.load(open(sys.argv[1]))["check"]["running"] else 1)' "$PROFILE/fc1.json" && break
  ui 'wait 2000' 'dump fc1.json'
done
ui 'menu check_show_damaged' 'wait 500' 'dump fc2.json' 'key Escape' 'wait 300'
check fc1.json 'not d["check"]["running"] and d["check"]["checked"] == 20 and d["check"]["with_dr"] >= 15 and d["check"]["verified"] >= 6' "the file check reads every file (FLAC MD5, DR)"
check fc2.json 'd["query"] == "check:damaged" and d["rows"] == d["check"]["damaged"]' "…and lists the damaged ones"
ui 'menu go_first_folder' 'wait 500' 'dump fo1.json' 'menu go_stats' 'wait 1500' 'dump st1.json' \
   'menu pin_first_album' 'wait 300' 'dump pn1.json'
check fo1.json 'd["nav"].startswith("Folder") and d["rows"] == 20 and d["subfolders"] == 5' "the folder view: every song under the music folder, its five folders as ways in"
check st1.json 'd["nav"] == "Stats" and d["stats"] is not None and d["stats"][0] >= 1 and d["stats"][2] == 20' "statistics: the plays of this run and the whole library"
# The years of the calendar: what was heard in this run was heard this year, and
# nothing last year (the profile is new). The year turns by this Mac's clock.
ui 'menu go_stats' 'wait 400' 'menu stats_this_year' 'wait 1500' 'dump sy1.json' 'menu stats_last_year' 'wait 1500' 'dump sy2.json' \
   'menu stats_month' 'wait 800'
check sy1.json 'd["stats"] is not None and d["stats"][0] >= 1' "statistics of this year of the calendar: the plays of this run"
check sy2.json 'd["stats"] is not None and d["stats"][0] == 0 and d["stats"][2] == 20' "…and none in the year before"
if python3 - "$PROFILE/sy1.json" <<'PY'
import json, sys, time
told = json.load(open(sys.argv[1]))["utc_offset_secs"]
assert told == time.localtime().tm_gmtoff, (told, time.localtime().tm_gmtoff)
PY
then echo "  ok   the app knows how far this Mac's clock is from UTC"
else echo "  FAIL the app's offset from UTC is not this Mac's"; exit 1
fi
check pn1.json 'd["pinned"] == 1' "an album is pinned to the sidebar"

echo "== library data, to a file and back"
# The library's own data (plays, favourites, playlists, saved searches) is written to a
# file that names songs from their music folder on, not by a place on this Mac. A file
# that knows more (as one from another device does) is merged in; twice changes nothing.
ui "menu data_export $WORK/data.json" 'wait 1000' 'dump ld1.json'
if python3 - "$WORK/data.json" "$WORK" "$WORK/data-more.json" <<'PY'
import json, sys
text = open(sys.argv[1]).read()
d = json.loads(text)
assert d["format"] == "oneum-library-data" and d["version"] == 1
assert len(d["songs"]) == 20, len(d["songs"])
assert all(song["file"].startswith("music/") for song in d["songs"]), d["songs"][0]
assert sys.argv[2] not in text, "the file tells where the music lies"
assert sum(song.get("plays", 0) for song in d["songs"]) >= 1 and d["plays"], "no plays"
assert [p["name"] for p in d["playlists"]] == ["드라이브"], d["playlists"]
assert d["searches"] == [{"name": "Late", "query": "year:2019-2020"}], d["searches"]
# What another device might know besides.
d["playlists"] += [{"name": "From Elsewhere", "songs": [0, 1, 2]}, {"name": "드라이브", "songs": [3]}]
d["searches"].append({"name": "Loud", "query": "dr:<8"})
json.dump(d, open(sys.argv[3], "w"))
PY
then echo "  ok   the file holds the 20 songs by folder and name, the plays, the playlist and the saved search"
else echo "  FAIL the library data file is not as expected"; exit 1
fi
ui "menu data_import $WORK/data-more.json" 'wait 1200' 'dump ld2.json' \
   "menu data_import $WORK/data-more.json" 'wait 1200' 'dump ld3.json' \
   "menu data_import $WORK/unsupported.txt" 'wait 600' 'dump ld4.json'
check ld1.json '"20" in (d["toast"] or "")' "the export says how much it wrote"
check ld2.json 'sorted(p[0] for p in d["playlists"]) == sorted(["드라이브", "드라이브 (2)", "From Elsewhere"])' "a file from elsewhere is merged in: its new playlist, and one whose name was taken, marked"
check ld2.json 'd["smart_playlists"] == [["Late", "year:2019-2020"], ["Loud", "dr:<8"]]' "…and its saved search"
check ld3.json 'len(d["playlists"]) == 3 and len(d["smart_playlists"]) == 2' "taking the same file in again changes nothing more"
check ld4.json 'len(d["playlists"]) == 3 and d["toast"] is not None and d["library_tracks"] == 20' "a file that is not library data is refused, and said so"

echo "== a copy of the library, and what is gone brought back from it"
# (A copy is made by itself a minute after the first start and then about once a day,
# so there may be one already: here another is asked for, the newest. What it is taken
# in by are the buttons of Settings ▸ Library, which are pressed where the state says.)
backup_button() { # backup_button <state> <which>
  python3 -c 'import json, sys
x, y, w, h = json.load(open(sys.argv[1]))["backups"]["shown"][int(sys.argv[2])]
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/$1" "$2"
}
ui 'menu backup_make' 'wait 900' 'menu open_playlist From Elsewhere' 'wait 300' 'menu playlist_delete' 'wait 500' 'key Enter' 'wait 600' 'dump bk1.json' \
   'menu settings' 'wait 600' 'click 380 166' 'wait 400' 'scroll 550 500 -6000' 'wait 700' 'dump bk2.json'
ui "$(backup_button bk2.json 0)" 'wait 500' 'scroll 550 500 -6000' 'wait 600' 'dump bk3.json'
ui "$(backup_button bk3.json 1)" 'wait 1200' 'dump bk4.json' 'key Escape' 'wait 300'
check bk1.json 'len(d["playlists"]) == 2' "a playlist is deleted after a copy was made"
check bk2.json 'd["settings_tab"] == "Library" and len(d["backups"]["made"]) in (1, 2) and not d["backups"]["open"]' "Settings ▸ Library tells of the copy"
check bk3.json 'd["backups"]["open"] and len(d["backups"]["shown"]) == 1 + len(d["backups"]["made"])' "…and lists it at a press of its button"
check bk4.json 'sorted(p[0] for p in d["playlists"]) == sorted(["드라이브", "드라이브 (2)", "From Elsewhere"]) and len(d["smart_playlists"]) == 2 and "20" in (d["toast"] or "")' "taken in, it brings the playlist back, and nothing is there twice"

echo "== the smart playlist editor"
# What the editor shows is pressed by the names its state gives (src/ui/smart_editor.rs):
# the window is as tall as its conditions, and they scroll.
press() { # press <name>…
  for name in "$@"; do
    ui 'dump ed.json'
    ui "$(python3 -c 'import json, sys
x, y, w, h = json.load(open(sys.argv[1]))["smart_editor"]["shown"][sys.argv[2]]
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/ed.json" "$name")" 'wait 250'
  done
}
ui 'menu new_smart_playlist' 'wait 600' 'dump se0.json'
check se0.json 'd["smart_editor"] is not None and d["smart_editor"]["query"] == "" and d["smart_editor"]["original"] is None' "File → New Smart Playlist opens the editor, with nothing chosen"
# (The name's field has the keyboard. The genre that is offered first is the one with
# the most songs; the order and the number of songs are further down.)
ui 'text Rock by title' 'wait 200'
press genre_pick:0
ui 'dump se1.json'
# (The format row: lossless finds none of the Rock songs, which are MP3s; lossy all.
# The length is typed in whole minutes: the test songs are all under one.)
press format:1
ui 'dump se1f.json'
press format:3
ui 'dump se1h.json'
press format:2 length_to
ui 'text 0' 'wait 250' 'dump se1l.json' 'scroll 590 400 -600' 'wait 400' 'scroll 590 400 -600' 'wait 400'
press order:1
# (An order brings the button that turns it round: what is below moves down.)
ui 'scroll 590 400 -600' 'wait 400'
press limit:1
ui 'dump se2.json'
press save
ui 'wait 500' 'dump se3.json'
check se1.json 'd["smart_editor"]["query"] == "genre:Rock" and d["smart_editor"]["songs"] == 6 and d["smart_editor"]["name"] == "Rock by title"' "a tap on a genre of the library makes it a condition, and the editor says how many songs it finds"
check se1f.json 'd["smart_editor"]["query"] == "genre:Rock format:lossless" and d["smart_editor"]["songs"] == 0' "…the format row asks for lossless files: none of these"
check se1h.json 'd["smart_editor"]["query"] == "genre:Rock format:hires" and d["smart_editor"]["songs"] == 0' "…hi-res files: none of these either"
check se1l.json 'd["smart_editor"]["query"] == "genre:Rock format:lossy length:<=0" and d["smart_editor"]["songs"] == 6' "…lossy ones, and a length typed in minutes"
check se2.json 'd["smart_editor"]["query"] == "genre:Rock format:lossy length:<=0 sort:title limit:25"' "…an order and a number of songs join it"
check se3.json 'd["smart_editor"] is None and d["nav"] == "Smart(\"Rock by title\")" and d["rows"] == 6 and d["smart_playlists"][-1] == ["Rock by title", "genre:Rock format:lossy length:<=0 sort:title limit:25"] and len(d["smart_playlists"]) == 3' "Save keeps it as a smart playlist and opens it with its songs"
# A search longer than can be kept is not cut but refused, and the editor says so.
LONG=$(python3 -c 'print("x" * 301)')
ui 'menu new_smart_playlist' 'wait 600' 'text Too long' 'wait 200'
press words
ui "text $LONG" 'wait 300'
press save
ui 'wait 300' 'dump se4.json'
press cancel
ui 'wait 300' 'dump se5.json'
check se4.json 'd["smart_editor"] is not None and d["smart_editor"]["too_long"] and len(d["smart_editor"]["query"]) == 301 and len(d["smart_playlists"]) == 3' "a search too long to keep stays whole in the editor and is not saved"
check se5.json 'd["smart_editor"] is None and len(d["smart_playlists"]) == 3' "…and Cancel leaves the list as it was"
# Songs played, but not in the last year: a row of its own, further down.
ui 'menu new_smart_playlist' 'wait 600' 'text Not lately' 'wait 200' 'scroll 590 400 -600' 'wait 400' 'scroll 590 400 -600' 'wait 400'
press unplayed:4
ui 'dump se6.json'
press cancel
check se6.json 'd["smart_editor"]["query"] == "played:>365d" and d["smart_editor"]["songs"] == 0' "a song last played over a year ago is asked for with a tap (none here: the test songs were played today or never)"
# A song a rescan brings while the editor is open is counted with the rest (the count
# was kept for the search alone and stayed as it was).
ui 'menu new_smart_playlist' 'wait 600' 'text Newcomer' 'wait 200'
press words
ui 'text Newcomer' 'wait 300' 'dump se7.json'
ffmpeg -v error -y -f lavfi -i "sine=frequency=550:duration=3:sample_rate=44100" \
  -metadata title="Newcomer" -metadata artist="Smoke" "$MUSIC/newcomer.flac"
ui 'menu rescan' 'wait 2500' 'dump se8.json'
press cancel
rm "$MUSIC/newcomer.flac"
ui 'menu rescan' 'wait 2500' 'dump se9.json'
check se7.json '"Newcomer" in d["smart_editor"]["query"] and d["smart_editor"]["songs"] == 0' "a search for a song that is not there finds none"
check se8.json 'd["library_tracks"] == 21 and d["smart_editor"]["songs"] == 1' "…a rescan brings it while the editor is open, and the editor counts it"
check se9.json 'd["smart_editor"] is None and d["library_tracks"] == 20' "…(taken away again)"

echo "== quit and restore"
ui 'key Space' 'wait 300' 'dump q0.json' 'quit'
sleep 2
# shellcheck disable=SC2086
scripts/dev/run.sh "$PROFILE" $MODE >/dev/null
ui 'dump q1.json' 'quit'
python3 - "$PROFILE/q0.json" "$PROFILE/q1.json" <<'PY'
import json, sys
a, b = (json.load(open(p)) for p in sys.argv[1:3])
ok = (b["state"] == "Paused" and b["current"] == a["current"] and b["queue_len"] == a["queue_len"]
      and b["queue_index"] == a["queue_index"] and abs(b["position_ms"] - a["position_ms"]) < 1500
      and b["volume"] == 0 and b["library_tracks"] == 20)
print(("  ok   " if ok else "  FAIL ") + "restart restores queue, track, position and volume, paused")
if not ok:
    print("       before:", a["state"], a["current"], a["position_ms"], a["queue_index"]); print("       after: ", b["state"], b["current"], b["position_ms"], b["queue_index"], b["volume"])
    sys.exit(1)
PY
echo "== a missing song is linked to a file by hand"
# A song that was given a heart loses its file, and a file comes with its title by its
# artist in another format: nothing a scan links by itself. The window offers the
# file; linked, the song is no longer missing, and the notice's button takes it back.
RELINK="$MUSIC/relink"
mkdir -p "$RELINK"
ffmpeg -v error -y -f lavfi -i "sine=frequency=330:duration=12:sample_rate=44100" \
  -metadata title="Relink Me" -metadata artist="Smoke" "$RELINK/gone.flac"
# shellcheck disable=SC2086
scripts/dev/run.sh "$PROFILE" $MODE >/dev/null
ui 'front' 'resize 1180 760' 'wait 400' 'menu rescan' 'wait 2500' \
   'click 200 20' 'wait 200' 'text Relink Me' 'wait 500' 'click 500 96' 'wait 300' 'menu song_toggle_favorite' 'wait 500' \
   'dump rl0.json' 'click 200 20' 'wait 100' 'key Escape' 'wait 300'
rm "$RELINK/gone.flac"
ffmpeg -v error -y -f lavfi -i "sine=frequency=440:duration=15:sample_rate=44100" -c:a libmp3lame \
  -metadata title="Relink Me" -metadata artist="Smoke" "$RELINK/kept.mp3"
press_relink() { # press_relink <name, or the start of one>
  ui 'dump rl.json'
  ui "$(python3 -c 'import json, sys
shown = json.load(open(sys.argv[1]))["relink"]["shown"]
x, y, w, h = next(at for name, at in sorted(shown.items()) if name.startswith(sys.argv[2]))
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/rl.json" "$1")" 'wait 300'
}
ui 'menu rescan' 'wait 3000' 'menu relink_missing' 'wait 800' 'dump rl1.json'
press_relink song-
ui 'wait 900' 'dump rl2.json'
press_relink link-0
ui 'wait 1200' 'dump rl3.json' 'key Escape' 'wait 400' 'dump rl4.json'
ui "$(python3 -c 'import json, sys
x, y, w, h = json.load(open(sys.argv[1]))["toast_button"]
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/rl4.json")" 'wait 1500' 'menu relink_missing' 'wait 800' 'dump rl5.json'
# Linked again: the window itself takes the link back, whatever became of the notice.
press_relink song-
ui 'wait 900'
press_relink link-0
ui 'wait 1200' 'dump rl6.json'
press_relink undo
ui 'wait 1500' 'dump rl7.json' 'key Escape' 'wait 300'
check rl0.json 'd["library_tracks"] == 21 and d["rows"] == 1' "a new song is in the library, and has a heart"
check rl1.json 'd["library_tracks"] == 22 and len(d["relink"]["missing"]) == 1 and d["relink"]["chosen"] is None' "its file gone, File → Relink Missing Songs lists it"
check rl2.json 'd["relink"]["chosen"] == d["relink"]["missing"][0] and [c[1] for c in d["relink"]["candidates"]] == ["SameTitle"]' "…and offers the file with its title by its artist"
check rl3.json 'd["library_tracks"] == 21 and d["relink"]["missing"] == [] and "Relink Me" in d["toast"] and d["toast_button"] is not None' "linked to that file, the song is missing no more, and the notice has a button"
check rl5.json 'd["library_tracks"] == 22 and len(d["relink"]["missing"]) == 1' "…which takes the link back: the song is missing again"
check rl6.json 'd["relink"]["missing"] == [] and d["relink"]["last"] is not None and "undo" in d["relink"]["shown"]' "linked once more, the window names the link and has a button to take it back"
check rl7.json 'd["library_tracks"] == 22 and len(d["relink"]["missing"]) == 1 and d["relink"]["last"] is None' "…and that button takes it back as well"

echo "== songs in the library more than once"
# A copy of a song in another folder: File ▸ Duplicates and Other Editions lists the
# two side by side; the copy taken out (asked first, in the window) hands its heart to
# the one that stays and is passed by at the next scan; the notice's Undo puts it back.
# No music file is touched.
DUP="$MUSIC/dup"
mkdir -p "$DUP"
cp "$MUSIC/아이유/꽃갈피/02 꽃.flac" "$DUP/02 꽃.flac"
files_sum() { find "$MUSIC" -type f -exec md5 -q {} + | sort | md5 -q; }
files_before=$(files_sum)
press_in() { # press_in <window> <name, or the start of one>
  ui 'dump pw.json'
  ui "$(python3 -c 'import json, sys
shown = json.load(open(sys.argv[1]))[sys.argv[2]]["shown"]
x, y, w, h = next(at for name, at in sorted(shown.items()) if name.startswith(sys.argv[3]))
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/pw.json" "$1" "$2")" 'wait 300'
}
ui 'menu rescan' 'wait 3000' 'menu show_duplicates' 'wait 1500' 'dump du1.json'
press_in duplicates group-0
ui 'wait 300' 'dump du2.json'
copy_index=$(python3 -c 'import json, sys
songs = json.load(open(sys.argv[1]))["duplicates"]["groups"][0]
print([kin for _, kin in songs].index("Copy"))' "$PROFILE/du2.json")
press_in duplicates "remove-$copy_index"
ui 'wait 300' 'dump du3.json'
press_in duplicates "confirm-$copy_index"
ui 'wait 1500' 'dump du4.json' 'key Escape' 'wait 400' 'dump du5.json'
ui 'menu rescan' 'wait 2500' 'dump du6.json'
ui "$(python3 -c 'import json, sys
x, y, w, h = json.load(open(sys.argv[1]))["toast_button"]
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/du5.json")" 'wait 1500' 'dump du7.json'
check du1.json 'd["library_tracks"] == 23 and len(d["duplicates"]["groups"]) == 1 and [k for _, k in d["duplicates"]["groups"][0]] == ["First", "Copy"]' "File ▸ Duplicates and Other Editions lists the song and its copy"
check du2.json 'd["duplicates"]["chosen"] is not None and "preview-0" in d["duplicates"]["shown"] and "remove-1" in d["duplicates"]["shown"]' "…side by side, each to be listened to and taken out"
check du3.json 'd["duplicates"]["asking"] is not None and d["library_tracks"] == 23' "…taking one out is asked first"
check du4.json 'd["library_tracks"] == 22 and "꽃" in (d["toast"] or "") and d["duplicates"]["groups"] == []' "…and done: the copy is out, the notice says so"
check du6.json 'd["library_tracks"] == 22' "…and a scan passes its file by"
check du7.json 'd["library_tracks"] == 23 and d["toast"]' "the notice's Undo puts it back"
[ "$(files_sum)" = "$files_before" ] && echo "  ok   no music file was touched" || { echo "  FAIL a music file changed"; exit 1; }

echo "== album details corrected in the library"
# Four songs chosen in the song list; Song ▸ Correct Album Details: the album and the
# disc number set for all of them, every song shown with what changes before anything
# is; applied, the songs are found under the new album; the files are as they were;
# the notice's Undo gives the songs what they had.
# (All Songs by the script's command: a pinned album lies where its row was.)
ui 'menu go_songs' 'wait 300' 'click 200 20' 'wait 200' 'text album:"greatest hits"' 'wait 500' \
   'click 400 93' 'wait 200' 'key a cmd' 'wait 300' 'menu song_correct' 'wait 600' 'dump co1.json' \
   'menu correct set album Smoke Hits' 'menu correct set disc 2' 'wait 600' 'dump co2.json'
press_in correct apply
ui 'wait 1500' 'dump co3.json' 'click 200 20' 'wait 200' 'key a cmd' 'text album:"smoke hits"' 'wait 500' 'dump co4.json'
ui "$(python3 -c 'import json, sys
x, y, w, h = json.load(open(sys.argv[1]))["toast_button"]
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/co4.json")" 'wait 1500' 'click 200 20' 'wait 200' 'key a cmd' 'text album:"smoke hits"' 'wait 500' 'dump co5.json' \
   'click 200 20' 'wait 100' 'key Escape' 'wait 300'
check co1.json 'len(d["correct"]["songs"]) == 4 and d["correct"]["album"]["text"] == "Greatest Hits" and d["correct"]["changed"] == 0' "Song ▸ Correct Album Details opens for the four chosen songs, nothing changed yet"
check co2.json 'd["correct"]["changed"] == 4 and d["correct"]["lines"][0]["changes"] == [["Greatest Hits", "Smoke Hits"], ["", "2"]]' "…every song is shown with what will change"
check co3.json 'd["correct"] is None and "4" in (d["toast"] or "")' "…applied, and the notice says how many"
check co4.json 'd["rows"] == 4' "…the songs are found under the corrected album"
check co5.json 'd["rows"] == 0' "the notice's Undo gives them what they had"
# On the page of an album: renamed there, the page stays and is the renamed album's.
ui 'menu go_first_album' 'wait 500' 'dump cp0.json' 'click 400 330' 'wait 200' 'key a cmd' 'wait 300' 'menu song_correct' 'wait 600' \
   'menu correct set album Renamed Here' 'wait 500' 'dump cp1.json'
press_in correct apply
ui 'wait 1500' 'dump cp2.json'
ui "$(python3 -c 'import json, sys
x, y, w, h = json.load(open(sys.argv[1]))["toast_button"]
print(f"click {x + w / 2:.0f} {y + h / 2:.0f}")' "$PROFILE/cp2.json")" 'wait 1500' 'dump cp3.json' 'menu go_songs' 'wait 300'
check cp1.json 'd["correct"]["changed"] == len(d["correct"]["songs"]) == d["rows"]' "on an album's page the songs of the album are corrected…"
if python3 - "$PROFILE/cp0.json" "$PROFILE/cp2.json" "$PROFILE/cp3.json" <<'PY'
import json, sys
before, renamed, undone = (json.load(open(path)) for path in sys.argv[1:4])
assert before["nav"].startswith("Album("), before["nav"]
assert renamed["nav"].startswith("Album(") and renamed["nav"] != before["nav"], renamed["nav"]
assert renamed["first_rows"] == before["first_rows"], renamed["first_rows"]
assert undone["nav"] == before["nav"] and undone["first_rows"] == before["first_rows"], undone["nav"]
PY
then echo "  ok   …the page stays open as the renamed album's, and Undo makes it the old one's again"
else echo "  FAIL the album's page did not follow"; exit 1
fi
[ "$(files_sum)" = "$files_before" ] && echo "  ok   the files are as they were" || { echo "  FAIL a music file changed"; exit 1; }
rm -rf "$DUP"
ui 'quit'
echo "SMOKE TEST PASSED"
