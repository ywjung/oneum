# OnEum release notes

What changes for the person using the app, version by version. The detailed log by date (what was fixed and why, what was checked and what was not) is in [CHANGELOG.md](CHANGELOG.md) (in Korean); the present state and what is left is in [docs/STATUS.md](docs/STATUS.md) (in Korean). [한국어](RELEASE_NOTES.md)

| Version | Date | Where it is |
|---|---|---|
| [0.6.0](#060--2026-12-29) | 2026-12-29 | In review for the App Store (iPhone and Mac). Not released elsewhere yet. |
| [0.5.1](#051--2026-12-25) | 2026-12-25 | Never released. Everything it fixed is in 0.6.0. |
| [0.5.0](#050--2026-12-25) | 2026-12-25 | [GitHub release v0.5.0](https://github.com/ywjung/oneum/releases/tag/v0.5.0) (a pre-release, 2026-12-25: macOS, Windows and Android). iPhone and Mac: submitted to App Review, Android: on Google Play's test tracks too (2026-12-25). |
| [0.4.0](#040--2026-12-06) | 2026-12-06 | iPhone: out on the App Store (2026-12-07). Mac: submitted to App Review (2026-12-06, build 470, released when approved; in place of the waiting 0.3.1). Android: out on Google Play's internal and closed tests (2026-12-06). Mac and Windows: the builds to download are made, not published. |
| [0.3.1](#031--2026-12-02) | 2026-12-02 | Android: out on Google Play's internal test, the closed test was sent for review (2026-12-02). iPhone and Mac: submitted to App Review (2026-12-03, build 298, released when approved; for the Mac in place of the waiting 0.3.0). Mac and Windows: the builds to download are made, not published. |
| [0.3.0](#030--2026-12-01) | 2026-12-01 | iPhone: out on the App Store (2026-12-03). Android: out on Google Play's internal and closed tests. Mac: submitted to review for the Mac App Store (2026-12-02, in place of the waiting 0.2.0), replaced by 0.3.1 the next day; the dmg to download is built only. Windows: built only. Not on the GitHub release yet. |
| [0.2.0](#020--2026-11-26) | 2026-11-26 | iPhone: App Store (since 2026-11-27). Mac: submitted to the Mac App Store, and replaced by 0.3.0 before a result came (never in the store). Android: closed test on Google Play, and the APK of the GitHub release. |
| [0.1.0](#010--2026-11-12) | 2026-11-12 | The first version. GitHub release v0.1.0 (a pre-release, 2026-11-22: macOS and Windows), iPhone: App Store (2026-11-25). |

## 0.6.0 — 2026-12-29

This version backs up the library's data by itself, is controlled from widgets and by Siri on the iPhone, and can keep albums of a NAS on the device. 0.5.1 never came out, so its fixes, listed below, arrive with this version too.

**The first scan after the update reads every music file once more** (a change of 0.5.1). With many songs it takes a while; you can listen meanwhile, and play history, ratings and playlists stay as they are.

### New
- **Automatic backups.** About once a day favourites, ratings, play history, corrected song details, places to resume from, playlists and saved searches are copied on the device (the latest three, and one from each of the three weeks before). Choose a date under Settings → Library → Automatic Backups and restore it: it is merged with what is there, and nothing that is there is deleted. When the data is damaged, the app opens with the latest sound backup in place of an empty library. The music files themselves are not backed up.
- **Exporting and importing** now carry corrected song details and the places to resume long tracks from.
- **Albums of a network folder (NAS, WebDAV) kept on the device.** **Keep on This Device** in the folder's page fetches the songs of the folder with their covers and lyrics. They then play without the network and are part of search and playlists. A broken connection is taken up again, and the fetching stops before the device runs out of space. **Delete from This Device** deletes only the copies. Songs of media servers (DLNA) cannot be kept.
- **iPhone: buttons in the Home Screen widgets** (from iOS 17). Play/pause in the small widget; previous, play/pause and next in the medium one. They work without opening the app.
- **iPhone: Siri and Shortcuts.** Play, pause, next song, previous song, shuffle favourites and play a playlist, by voice or in the Shortcuts app. Smart playlists cannot be asked for yet.

### Good to know
- The widgets' buttons and the Shortcuts app were tried only in the iOS Simulator. Speaking to Siri, a real iPhone and fetching from a real NAS have not been checked yet.
- The details are in the 0.6.0 section of [CHANGELOG.md](CHANGELOG.md) (in Korean).

## 0.5.1 — 2026-12-25

Nothing new in this version. It fixes what was found by tests, made for this, that move every part of the app in any order.

**The first scan after the update reads every music file once more.** Tags are read in another way now, and songs whose length was wrong get the right one. With many songs it takes a while; you can listen meanwhile, and play history, ratings and playlists stay as they are.

### Fixed
- **Playback.** The beginning of a song could be heard twice when the speed or a sound setting was changed just as one song followed another. A song with no sound in it at all is passed over, and the app says so.
- **File formats.** MP3 files of a variable bit rate with no length in their header no longer end halfway. FLAC, MKA, MP4, WAV and WavPack files without a length, WAV and AIFF files of a recorder that lost its power, 32-bit stereo FLAC, and the AIFF-C files macOS makes play as they should.
- **Tags.** One value that cannot be read, such as an odd year, no longer takes the title, artist, album and cover with it. More tags in the old Korean encoding and in the way old versions of iTunes wrote them are read.
- **Library.** Ratings and play counts stay when a drive goes away for a moment during a scan. When a copy is deleted or a file moved, the file that is left takes over the rating, the play count and the places in playlists. Korean names written in composed and decomposed form are one name. Taking in library data no longer makes a playlist a second time, and a CUE sheet that was edited with its time kept is read again where its size differs.
- **Network.** When a file on the server changes while it plays, the app reports an error in place of noise. One folder without permission no longer has every song after it refused, and songs of media servers that write spaces in their addresses play.
- **Windows and panels.** Zoomed in (⌘+) or in a small window, buttons no longer lie over each other or outside. The page of an album stays open after its details are corrected. The window no longer stands still while the output devices are asked for.
- **Windows.** Playback goes on when a setting of the output device changes or the computer wakes from sleep. Songs of a music folder added by a path such as `\\?\C:\…` no longer come in twice. The scan of a folder with junctions that lead to each other comes to its end.
- **iPhone.** Settings, presets and smart playlists are no longer lost when the app is started after a restart, before the phone is unlocked. No empty screen when you come back to the app after listening in the background.
- **Android.** What you chose stays when the system ends the app while files are being chosen. The widget no longer says "playing" after the app has ended, and its play button works after a long pause (Android 15).
- Everything else that was fixed is in the 0.5.1 section of [CHANGELOG.md](CHANGELOG.md) (in Korean). It has not been tried on a real iPhone, Android phone, Windows PC or NAS yet.

## 0.5.0 — 2026-12-25

This version adds what was missing next to widely used music players, and fixes what another review of the whole program found.

**The first scan after the update reads every music file once more.** Composers and several artists of one song were not read before. With many songs it takes a while; you can listen meanwhile, and play history, ratings and playlists stay as they are.

### New
- **Songs of several artists.** A song whose tag names several artists (several values, `;`, ` / `) is on the page of each. `A feat. B` is a song of A, and B's page shows it among the albums B appears on, after B's own.
- **Composers.** The names of the composers with their songs, gathered as genres are. A composer in Song Info leads there. The search finds composers by name, and `composer:`, `conductor:` and `work:` say where to look.
- **Correct Song Details.** The window that corrected album details now corrects artist, genre and year too, and for a single song its title and track number. What changes is shown first, it can be taken back, and music files are not changed.
- **Play Songs Like This.** Plays the song you chose, then 24 songs from your library close to it in genre, artist and year. Nothing goes online.
- **Duplicates and other editions** (File → Duplicates and Other Editions…, on phones Settings → Library). Copies of one file, the same recording in another format, and other editions such as live or remastered, side by side to listen to. A copy can be taken out of the library: the song that stays takes over its history and rating, it can be taken back, and the file is left alone.

### Fixed
- **History.** Songs heard while the disk is full count in the plays and the history too. A pinned album stays pinned when its name is corrected or its tags or folder change. When a music folder is taken out, corrected details go over to the same file in another folder.
- **Search and lyrics.** Titles with double quotes in them, such as `12" Mix`, are found as they are typed. When the lyrics in the tag carry no times and the `.lrc` beside the song does, the ones that follow the song are used.
- **Sound.** With crossfade, a next file that opens late no longer cuts off the end of the song. Volume turned down in a pause is there from the first moment, and there is no click when the system's default output changes. An output that stopped comes back with **Try Again**. While a headphone correction is edited, other sound settings no longer replace what is being heard.
- **Network folders.** `.mka` and `.webm` are shown, a sleeping NAS is given a second chance, and a folder cut at 10,000 entries says so.
- **Mac and Windows.** **Play Selection** for a song of the queue no longer replaces the queue. The equalizer and Correct Song Details fit a small window or one that is zoomed in. What the mini player cannot show opens in the full window. The media overlay of Windows shows the cover and a position that moves.
- **iPhone and Android.** A chosen file that cannot be read is named. Songs being chosen stay chosen when the search changes. Files of one name brought in together are all kept. On Android the headphone button plays on after a long pause too, and lyrics and meters show in split screen.
- Everything else that was fixed is in the 0.5.0 section of [CHANGELOG.md](CHANGELOG.md) (in Korean).

## 0.4.0 — 2026-12-06

Two new features, and the fixes that came out of three reviews after 0.3.1 (one review that was handed in, and two readings of the whole program).

### New
- **Sound settings per output device** (Mac and Windows). With **Own Sound Settings for This Device** switched on (under Output in Settings → Playback), that device (a DAC, headphones, speakers) keeps its own equalizer, headphone correction, crossfeed, virtual speakers, room correction on or off, and output quality (match the song's sample rate, exclusive access, upsampling and its filter). When the device changes, its settings are in place before any sound goes out through it, and a song that was playing goes on where it was. Devices without settings of their own, and devices never seen before, play with the shared settings as before. What you are listening with is shown in the Signal Path of Song Info and in the meter deck's Output line as `own settings` or `shared settings`.
- **Song Info follows the music.** While the song that plays is the selected one, Song Info, the lyrics and the selection move on to the next song when it comes. Another song, or several, that you selected stay as they are.

### Fixed
- **Songs of a music folder that was away for a while (an unplugged drive) could leave the library**, and songs not yet walked could be removed when the drive went during a scan.
- **Another song of the same size, length and tags took over the stars and plays of a song that went.** Not where the sound is another. A song whose tags were changed as it was moved keeps its record, also one that was only played.
- **Importing library data gave a record to another song with a similar name.**
- **Phones: after a visit to another app, the first touch on the screen made the volume jump to it** (where the system took a touch that held the volume slider). The seek bar and a row being dragged in the queue did the same.
- **Android: plugging in earphones or connecting Bluetooth alone said "the output device was disconnected: paused"**; Back passed over the window on top and closed the page behind it; the notification's buttons did nothing after a long pause.
- **Commands of the Song menu and Song Info could act on the song next to the selected one** (right after a scan); Space and Return ran again and again while a key was held; another window opened over a question.
- **Covers**: with thousands of albums scrolled fast, the covers of the rows in view came last; covers that are not square were squeezed; photographed covers with an orientation lay on their side.
- **Playback**: Ogg files whose time does not start at 0, where a seek lands in Matroska and WebM, some AAC files that lost their end, the ends of two songs out of order in a crossfade, a song that stopped after its first moment and was not skipped.
- **Lyrics** with time stamps like `[00:15:80]`, the repair of old Korean encodings turning Western titles into Korean, the empty page of an artist opened under another spelling.
- **Network folders (NAS)**: the wrong account where folders with other accounts lie inside each other; items listed twice or left out in a media server's folder.
- **Windows**: two OnEums started when several files were opened at once; songs in the recycle bin came into the library when a whole drive is the music folder; exporting a playlist whose name has characters a file cannot have.
- **iPhone**: a file of a linked folder opened from another app was copied and became a second song; after the app was installed again the widget showed the song of the installation before.

### Good to know
- Sound settings per device were checked with tests (pretend devices) and between two output devices of this Mac. Not with a real USB DAC, headphones or on Windows, and nothing was listened to. They are not on iPhone or Android.
- Some of the fixes were never run on a real iPhone, a real Android phone or on Windows ("확인하지 못한 것" in [CHANGELOG.md](CHANGELOG.md)).
- The details are under 0.4.0 in [CHANGELOG.md](CHANGELOG.md) (in Korean).

## 0.3.1 — 2026-12-02

Fixes from another review of the virtual speakers for headphones and of playback, both of which came with 0.3.0. Nothing new.

### Fixed
- **With the virtual speakers on, stereo music came out louder than it was at some pitches.** On music mastered up to full scale, peak protection set in. Everything is now turned down so far that no pitch gets louder than it was: with them on, stereo music is about 2.5 dB quieter (5.1 is turned down by 10.7 dB, 7.1 by 11.0 dB).
- Virtual speakers: **the last 2 ms of a song were not played** at the end of the queue and where a song with another number of channels or another sample rate follows. The side speakers of a 6.1 file that names no positions (±90° → ±110°).
- **The channels of 5.1 and 7.1 Opus files were out of order** (the voice in the centre came from the right, the rear left channel was left out). Opus with 3, 5, 6, 7 and 8 channels was affected.
- **Files with 4, 5, 7 or 8 channels that name no positions** (WAV with a plain header, CAF and the like) had channels in the wrong place or left out. They are placed by the number of their channels.
- **After a repeated section (A–B) was given up, the next song followed without the crossfade.**
- **A song that was next in the queue was skipped when its file was moved while music played.**
- A gap, or a missing crossfade, between very short songs (about a second), and the same after going back to the song before with "Stop after this song" on.

### Good to know
- Switching the virtual speakers changes the volume (see above). The tone is as it was.
- A WAV file whose mask of positions is exactly 3.1 (0xF) or 7.1 wide (0xFF) cannot be told from one that names no positions: it is played as a pair in front and a pair behind, or as ordinary 7.1.
- The details are in [CHANGELOG.md](CHANGELOG.md) (in Korean), "검토에서 나온 고침 (2026-12-02)".

## 0.3.0 — 2026-12-01

The fixes of three whole-code reviews since 0.2.0, and new features.

### New
- **Relink Missing Songs.** The songs whose file is gone (⚠) are listed in **File → Relink Missing Songs…** (on a phone: a song's ⋯ → **Relink…**, and Settings → Library). For a song, the files in the library that may be its file are shown, those with the same sound first, each with its path, album, length and quality. Listen, and the file you choose takes over the song's stars, heart, plays and places in playlists; the latest link can be taken back until the app is quit.
- **Virtual speakers for headphones.** With Settings → Playback → Headphones → **Virtual Speakers** on, both ears hear the music as from speakers standing in front (with responses measured at the two ears of a dummy head). Each channel of a 5.1 or 7.1 file is heard from where its speaker stands, in place of the mix to stereo. While on, they take the place of crossfeed. They do not follow the head as it turns, and they do not play Dolby Atmos files.
- **Search conditions**: `length:3-5` (minutes), `format:hires`, `played:>6m` (not played for a long time), `added:>1y`. The smart playlist editor has buttons for format, length, hi-res and songs not played lately.
- **A file whose tags were changed as it was moved is linked to its song** (a tagger such as Picard). The app keeps a print of each file's sound and links only where the sound is the same.
- **iPhone: importing a folder tells which files did not come** ("Imported 11 of 12", the names, and **Import Again**).
- Stars can be given with the keyboard and with a screen reader.

### Fixed
- **Another song of the same length and format took over the stars and plays** of a song that went.
- Return on a delete button in Settings deleted without asking; a headphone correction that was being edited was thrown away without a word.
- Saving from the search field cut a search longer than 300 characters without a word, so that the saved list differed from what the search showed.
- A network folder's password stayed in the system's store when the store refused to remove it (now it is said, and tried again at the next start); one song without access made a whole WebDAV share refuse for ten minutes.
- A playlist with more than 100,000 entries was cut without a word.
- With a right-click menu open, the arrow keys made the menu act on another song.
- After the end of the queue, sleep or a change of output device made playback start from the last song; a song added with "Play Next" was passed over.
- At speeds other than 1×, the sound dipped for a moment between songs; a linear-phase room correction came out late.
- A song whose genre was changed was still found under the old genre; "newest first" began with the songs without a year; names beginning with accented letters were sorted after Z.
- Renaming a folder in letter case only doubled its songs; moving a file that was opened alone into a music folder lost its record.
- Phone: songs chosen earlier came back chosen; the plus in the search field said nothing of what it does (it is the word **Save** now, and the buttons are as large as a finger).
- The rest of the fixes: see "전체 검토에서 나온 고침" (2026-11-27 and 2026-12-01) in [CHANGELOG.md](CHANGELOG.md).

### Faster
- Sorting by track number: 15 ms → 2 ms for 50,000 songs.
- Playback controls no longer wait while the database is busy for long (removing a folder, an import).

### To know
- The library's database gets a new format (version 9). A library opened with this version cannot be opened with 0.2.0 or earlier (a copy from before the upgrade is kept as `library.db.bak-v8`).
- At its first start, after the scan, the app makes the print of every file's sound once (about a second for 1,674 real files). Files moved before that are not linked by themselves.
- The iPhone app carries the full texts of the open-source licenses.

## 0.2.0 — 2026-11-26

The changes since the 0.1.0 that went to the App Store.

- **A smart playlist editor**: conditions are made and changed with buttons and fields, without typing a search.
- **The time listened in Statistics is the time really listened** (it was counted by the songs' lengths).
- Importing library data that fails half-way leaves nothing half in.
- Smart playlists with long names were merged into one when imported: fixed.
- The log holds no paths of files or folders.
- A crossfade keeps its length when the next song is known late.
- Android: a build for Google Play (it reads with the "Music and audio" permission, without all files access). Windows: a package for the Microsoft Store was prepared. Mac: a sandboxed build for the Mac App Store.
- The database is version 8: a library opened with 0.2.0 cannot be opened with 0.1.0.

## 0.1.0 — 2026-11-12

The first version. It began on macOS and grew to Windows, iPhone and Android; the build that went to the App Store was made on 2026-11-24.

- Plays local music files: FLAC, MP3, AAC, ALAC, WAV, AIFF, Ogg Vorbis, Opus, WavPack, Monkey's Audio and DSD, gapless, CUE sheets.
- Library: folder scanning and watching, search by Korean initial consonants and by conditions, smart playlists, stars, favourites and statistics, M3U8 import and export, import of an Apple Music library, export and import of the library's data.
- Sound: volume leveling (ReplayGain and the app's own analysis), equalizer, headphone correction profiles, crossfeed, room correction, upsampling, playback speed, crossfade, matching the output device's sample rate and exclusive output (macOS).
- Network: music of DLNA media servers and WebDAV folders, and lyrics from the internet that work only when switched on.
- Screen: lyrics (synced ones too), VU meter and spectrum, mini player, Korean and English, phone screens and widgets.

The whole list of features is in [README.en.md](README.en.md).
