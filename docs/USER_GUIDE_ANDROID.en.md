# OnEum User Guide (Android)

## Adding music
OnEum reads the music files on your phone where they are. Once, at the start, it has to be given the right to read music.

- **The right**: press **Allow Access** on the first page, and allow OnEum access to **music and audio** when the system asks. After two refusals the button opens OnEum's page of the system's settings, where it can be allowed. FLAC, MP3, AAC, ALAC, Ogg, Opus, WAV and AIFF files are read with this right alone.
- **All Files Access (Optional)**: to read the files Android does not count as audio, WavPack (.wv), Monkey's Audio (.ape) and DSD (.dsf, .dff), and what lies beside the music (cover pictures, lyrics (.lrc) and CUE files), allow OnEum in **Settings → Library → All Files Access (Optional)** with **Open Settings**. OnEum from Google Play does not have this row (Play does not permit that right to a music player): it shows the covers and lyrics that are inside the music files, it does not read CUE sheets (an album that is one file is not split into songs), and WavPack, Monkey's Audio and DSD files are played by choosing them with **Open Music Files** below.
- **The Music folder**: music in the phone's **Music** folder appears by itself. Put music there by connecting the phone to a computer with a cable, or with a file manager.
- **Other folders**: **Settings → Library → Add Folder** adds another folder, also one on a card or on a drive that is plugged in. The top of the storage and the Download folder itself cannot be chosen; folders inside them can.
- **Single files**: **Settings → Library → Open Music Files** plays the files you choose without adding their folder. The system's file screen opens in the Music folder (after you have chosen once, in the folder you were in last); to come back to the app without choosing, press the system's Back (inside a folder it goes up a level at a time first). They are not copied but read where they are, and the songs stay in the library. Of a file that cannot be read where it is (one on a cloud drive, say) OnEum keeps a copy, and deletes the copy when the song is removed from the library (the original stays as it is).

- Music that was added appears by itself within half a minute or so while OnEum is on the screen. To read it at once, press **Settings → Library → Rescan**.
- **Remove** leaves a folder's files as they are. Its songs only leave OnEum's lists.
- A music file in another app can also be opened with **Open with → OnEum**. Only a file is taken this way: a folder another app hands over is not opened (add folders under **Settings → Library**).
- OnEum only reads music files. It never changes or deletes files or their tags. Favourites, play counts and playlists are kept inside OnEum only.
- No account and no internet connection are needed (lyrics alone are also looked for on the internet if you switch that on in Settings).

## The screen
- **Tabs at the bottom**: Library · Search · Playlists · Settings. Pressing the open tab again returns to its first page.
- **Library**: Songs · Albums · Artists · Genres · Composers · Favorites · Listen Again · Folders · Statistics. What you have pinned comes first, under "Pinned". The time listened in Statistics is how long the plays that were counted were really listened to (a play counted before this was noted counts with its song's length).
- **Songs of several artists**: when a tag names the artists as several values, or with `;` or ` / ` between them, the song is on the page of each. The page of an artist who appears on a song (`A feat. B`) shows, after the artist's own albums, the albums the artist appears on. A comma and `&` can be part of a name, so they do not separate names.
- **Pinning**: press and hold an album, artist, genre, composer or playlist (or press ⋯ at the top right of its page) and choose **Pin to Library**: it is kept at the top of the library (up to 12). **Unpin** is in the same place.
- **‹** at the top left goes back to the page before. So does the phone's **Back** (a swipe from the edge of the screen, or the Back button). On the first page, Back puts OnEum behind what was there before, and the music plays on.
- In a long list, hold the right edge of the screen and drag up or down to move through it quickly.
- **The bar above the tabs**: the song that is playing. Press it to open the player on the whole screen.
- **Searching inside a list**: the magnifier at the top right of a list (songs, albums, artists, a playlist and so on) searches in that list only. Press the magnifier again to end the search.
- **Landscape**: turn the phone on its side and the screen turns with it (while auto-rotate is on). The player has the cover at the left and the buttons at the right, and the bar of the song that is playing moves beside the tabs.
- **TalkBack**: while it is on, it reads the buttons and the words on the screen. Swipe right or left with one finger to move to the next or the previous item, and double-tap to use it. A double tap on the search field brings up the keyboard. **Explore by touch** (touching the screen to hear what is there) does not work yet, and no frame is drawn around the item TalkBack is on. Long lists are moved with two fingers. What is said here was checked in the emulator and has not been checked on a real phone yet.
- **Widget**: the "Now Playing" widget on the home screen shows cover, title and artist with previous · play/pause · next. Press and hold an empty place on the home screen, choose **Widgets** and pick OnEum. While OnEum is running the buttons act at once and the app does not come to the front. After OnEum was swiped away in the list of recent apps the last song stays, and a press opens OnEum. A press on the cover or the title opens OnEum too.

## Listening
- Pressing a song in a list puts the whole list into the queue and plays from that song. **Play** and **Shuffle** above a list start from the top or in a shuffled order.
- **⋯** at the right of a song (or a long press on it): Play Next · Add to Queue · Play Songs Like This · Add to Playlist · Favorite · Go to Album · Go to Artist · Song Info · Show in Files · Remove. A removed song leaves the library and the playlists only; its file stays. A scan (as at every start) does not bring it back; **Settings → Library → Bring Back Removed Songs** takes all of them in again.
- **Play Songs Like This** plays that song, then 24 songs of the library that go with it (close in genre, artist and year). The queue there was is replaced.
- A long press on an album, artist, genre, composer or playlist: Play · Play Next · Add to Queue · Add to Playlist · Pin.
- **The player**: cover, title (press it for the album), heart (favourite), position, shuffle · previous · play · next · repeat, app volume. Under shuffle and repeat is what each stands at, in words (Shuffle Off · Shuffle On; Repeat Off · Repeat All · Repeat One); one that is on is coloured and stands on a tinted ground. **⌄** at the top left closes it, and so does pulling the cover down.
- The three buttons at the top right of the player choose what is shown in the cover's place: **Lyrics · VU Meter · Up Next**. Pressing the same button again brings the cover back.
- **Lyrics**: the lyrics in the file's tags or in an .lrc file of the same name. With time stamps the line being sung is followed, and pressing a line plays from there.
- **Find Lyrics Online** (Settings → General → Lyrics, off at first): while it is on, a song whose lyrics view is opened and whose file has no lyrics with time stamps is looked for on LRCLIB (lrclib.net); what is found is shown with the note "Lyrics found online (LRCLIB)" under it. Only the song's title, artist, album and length are sent (the service can see the internet address the request comes from), and what comes back is kept on the device, so the same song is not asked for twice. While it is off, nothing is asked.
- **VU Meter**: needles for the loudness of the left and right channel, a spectrum, and the file's format with the path the sound takes.
- **Up Next**: press a song to play from it; ⋯ removes it from the queue. Drag the **≡** handle at the right of a song to move it. **Save** keeps the queue as a playlist, **Clear Queue** empties it. Press **Select** and choose several songs: **Selected Songs…** moves them to the top, adds them to a playlist or takes them out of the queue, all at once.
- A menu that ⋯ brought up closes when you press outside it or pull its handle down.
- **Sleep Timer** and **Stop After Current Song** are under ⋯ of the song that is playing. While one is on it is shown at the bottom of the player; press those words to switch it off.
- **Repeating a section (A–B)** is under ⋯ of the song that is playing too. The section from where you choose **Repeat Section: Start Here (A)** to where you choose **Repeat Section: End Here (B)** is played over and over; **Stop Repeating Section** ends it. While it is on, the section is shown at the bottom of the player (pressing those words ends it too) and both places are marked on the seek bar. Another song ends it.
- **Show in Songs**, under ⋯ of the song that is playing, opens the song list at the place of that song.
- **Song Info** (under ⋯ of a song): album, artist, genres and composers (press one to go there), track number, length, format, leveling values, what the file check found, play count, what the file names besides (the label, and credits such as composer, lyricist and conductor), other versions of the same song in the library, for the song that is playing the signal path, and the folder the file is in. **Show in Files** opens that folder in the phone's Files app. Left open on the song that is playing, it moves on to the next song when that starts.
- Press the time at the right of the position to switch between the whole length and the time left. Press the speaker at the left of the volume to mute; press it again for the volume as it was.
- Playback goes on with the screen off and while another app is used. The notification, the lock screen and the buttons of headphones play, pause and skip. For about ten minutes after a pause the notification and the lock screen can still play on. After that, the buttons of the notification that is left play on if OnEum is still there, and open OnEum if the system has ended it (go on listening in the app). Emptying the queue or closing the app takes that notification away. The first time something plays you are asked whether notifications are allowed; music plays without them too. Swiping OnEum away in the list of recent apps ends playback.
- A phone call pauses the music, and it goes on when the call is over. When headphones are pulled out the music pauses rather than coming out of the speaker.
- Loudness is set with the phone's volume buttons. **App volume** in the player turns down OnEum's own sound only.

**When a song ends**, what follows is decided in the order below. Read from the top: the first line that applies is what happens (a filled dot is something that applies only while it is switched on).

```flow
The song nears its end
+ Repeating a section (A–B) :: At the end of the section (B) it goes back to its beginning (A). The song does not end
+ Stop After Current Song :: Playback stops after this song
+ Repeat One :: The same song again, from its beginning
The next song in the queue :: With shuffle, the next one of the shuffled order. Songs of one album follow without a gap; with crossfade on, others overlap
+ Repeat All :: After the last song of the queue, the first one
+ Radio :: With repeat off, five fitting songs are added to the end of the queue, and playback goes on
Stop :: With nothing to follow, playback stops
```

## Song lists
- **Sort**: above the lists of Songs, Favorites, a genre, a folder and a smart playlist, **Sort** puts the songs in order of title, artist, album, year, length, play count, rating, date added, last played or format. Choosing the same one again turns the order round; **Default Order** brings the usual one back.
- **Ratings**: under ⋯ of a song, press its rating (**No Rating** at first) to give it 1 to 5 stars; the stars in Song Info can be pressed too. Ratings are kept inside OnEum only, and files are not changed. **Sort** above a list can order by rating, and a search can ask for it: `rating:>=4`.
- **Select**: press **Select** above a list and press songs to choose several. **Selected Songs…** plays them, plays them next, adds them to the queue or to a playlist, makes them favourites or removes them, all at once. **Select All** chooses every song; **Done** ends it. **Selected Songs… → Correct Song Details** and **Correct Song Details…** on an album's page correct the title, artist, album, album artist, genre, year, disc number and track number of the chosen songs (title and track number when one song is chosen): choose Keep, Change or From the File for each field, see what changes for every song, then apply. Corrections are kept in the library only, music files are not changed, and **Undo** in the notice takes it back.
- A play is counted once half of a song (four minutes of a long one) has really been heard. A song that is skipped is not counted.

## Search
- The **Search** tab finds by title, artist, album and composer.
- Below the field, choose what to look for: **Songs · Albums · Artists**. Moving the results up or down puts the keyboard away.
- A search can be narrowed to a field: `artist:beatles` · `album:…` · `genre:jazz` · `year:1990-1999` · `format:flac` · `length:>=10` (minutes) · `fav:yes` · `plays:>=5` · `added:30d` · `played:>6m` (not heard for six months) · `format:hires` · `check:damaged` · `dr:<8`.
- A search can also say the order and the number of what it finds: `sort:plays` (most played first) · `sort:added` · `sort:rating` · `sort:-title` (`-` turns the order round) · `limit:50`. Kept as a smart playlist it makes a list such as "the 25 most played of four stars and more" (`rating:>=4 sort:plays limit:25`).
- **Keeping a search**: search for songs, press **Save** in the search field and give it a name: the search becomes a smart playlist. A search longer than 300 characters is not cut to fit: its length is told and nothing is saved.

## Playlists
- **＋** at the top right of the **Playlists** tab makes a new playlist. So does ⋯ → **Add to Playlist** on a song.
- Open a playlist and press **⋯** at the top right (or press and hold it in the list): Play · Play Next · Add to Queue · Pin · Rename · Export as M3U8 · Delete.
- Inside a playlist, drag the **≡** handle at the right of a song to move it. A song taken out with ⋯ → **Remove from Playlist** comes back with **Undo** in the message below.
- A **smart playlist** is a saved search. It gathers the songs that match each time it is opened. The magnifier button at the top of the Playlists tab makes a new one, and ⋯ → **Edit Conditions** changes one: type a name and set words, artist, genre, format, years, length, rating, favorites, times played, added within, played within, last played over, order and number of songs; below them it shows the search they make and how many songs it finds now. A condition without a button stays in the "Words" field as it was typed. Rename and Delete are under ⋯ too. A name another smart playlist has is not saved over, and deleting one asks first.
- **Settings → Library → Import Playlist** reads an M3U8 file. At most 100,000 entries are read from one file; where there are more, the app says that it stopped there. **Export as M3U8** asks where to keep the file.

## Media servers on the network
- **Library → Network** looks for media servers on the same network (the DLNA server of a NAS, say). OnEum talks to the network only when this page is opened and when a server is added. While the library has no music, the **Media Servers on the Network** button of the first page opens it.
- If the server does not appear, give its address in **Add by Address…** (a numeric address like `192.168.0.10`). An added server is remembered; press and hold it to remove it from the list.
- Press a server for the folders it presents. Pressing a song puts the songs of that folder into the queue and plays from that one; press and hold for **Play Next** and **Add to Queue**. **Play** and **Add to Queue** above apply to the whole folder.
- A server's songs do not become part of the library. They are not in the song lists, the search or the statistics, and cannot be made favorites or put into playlists. They stay in the queue, so listening can go on the next time OnEum is opened.
- What plays is what the server gives as the original file: FLAC · WAV · AIFF · ALAC · AAC (MP4) · MP3 · Ogg Vorbis · Opus · WavPack · Monkey's Audio (APE) · DSD. A song is taken into memory as it arrives, and volume leveling (ReplayGain) is not applied to a server's songs.
- **Network folders (WebDAV)**: a folder that a NAS shares over WebDAV can be looked through and played. In **Add a Network Folder…** enter the folder's address (like `https://nas.local:5006/music/`), a user name and a password, and press **Connect**. An added folder is remembered under "Network Folders"; a long press removes it from the list (and its password with it). Inside, folders and music files are shown as for a media server (a song's title is its file name), and the songs do not become part of the library.
- **The password, and how safe the connection is**: the password is kept only in the phone, encrypted (the key is in the Android Keystore, where the app itself cannot read it). Which server it is for and the fingerprint of the certificate you trusted are kept with it, and the password is used only for a folder at that server with that certificate. It is in neither the settings file, the log nor a file of the library's data. An `http://` address is not encrypted: over it the password is never sent as it is, and only Digest authentication is used. A NAS that takes the password only as it is (Basic authentication) cannot be reached at an `http://` address: switch on HTTPS for WebDAV in its settings and use the `https://` address. If the NAS uses a certificate it made itself, the first connection shows the certificate's fingerprint: compare it with the one your NAS shows in its own settings and press **Trust and Connect**; from then on the app connects only while the server shows that certificate. SMB shares cannot be opened yet. If the NAS refuses the name and password, that password is not sent again for ten minutes (so that a wrong password sent with every song does not get this device blocked by the NAS): if you changed the password on the NAS, remove the folder from the list and add it again.

## The order the sound passes through
What OnEum does between the file and the sound that goes out is always in the order below. A filled dot is a step taken only in that case (violet: something switched on in Settings, teal: a conversion needed to send the sound out, amber: peak protection); with nothing switched on, the file's sound goes out as it is.

```flow
File :: Read from storage or from the server
Decoding :: The compressed data becomes samples. DSD becomes PCM
~ Channel mapping :: Mono and 5.1/7.1 files only, to stereo
+ Virtual speakers :: For headphones. While on, in place of channel mapping and crossfeed: each channel from where its speaker stands
+ Volume leveling :: Each song is turned up or down by its own amount
~ Resampling · upsampling :: Only when the song's sample rate is not the output's
+ Playback speed :: At any speed but 1×
+ Crossfade :: The end of one song overlaps the beginning of the next
+ Equalizer :: The tone you chose
+ Headphone correction :: The filter that corrects your headphones
+ Crossfeed :: Mixes a little of left and right for headphones
+ Room correction :: The filter that corrects room and speakers
! Peak protection :: Only at moments above full scale, and only for those moments
+ App volume :: Below 100%
Output :: What comes after it is up to the system and to earphones, speakers or a DAC
```

- The steps that the song now playing really passes are shown at the bottom of the player's **VU meter** screen.
- Volume leveling takes its values from the file's ReplayGain tags first; only values the tags lack are filled in from what the app measured (**Analyze Songs Without Tags** under Settings → Playback). A song with no value at all plays as it is.

## Settings
- **Library**: Rescan, Open Music Files, importing a playlist, the music folders (adding, removing, and **Show** in the Files app), and the **file check**: it reads every music file to the end and finds damage, dynamic range and true peak. **Show Damaged** lists the damaged files, if there are any. A song whose file is gone can be linked by hand from its ⋯ → **Relink…**, or from **Relink Missing Songs** at the bottom of this screen: the files in the library that may be its file are shown (the same sound at the start first, then the same size or format, then the same title and artist). **Listen** plays one, and **Link the Record to This File** hands the song's stars, heart, plays and places in playlists over to it; until the app is quit, **Undo** in the notice takes the link back. When a song is in the library more than once (copies, other formats, other editions such as live or remastered), **Duplicates and Other Editions** at the very bottom shows them side by side to compare, listen to and remove from the library (the song that stays takes over the removed one's record, the file stays as it is, and **Undo** in the notice takes it back). **Compare Side by Side…** under the other versions in Song Info opens the same window.
- **Importing an Apple Music library** (Settings → Library): save an XML file on the Mac with **File → Library → Export Library** in Apple Music, move it to the phone and choose it: play counts, last played, date added, loved songs and playlists are brought over. Songs are found by the folder they are in and their file name, so this fits songs whose folders were copied from the Mac as they are. Music files are not changed.
- **Exporting and importing your history** (**Library Data** under Settings → Library): **Export to a File** saves play counts, the plays themselves (each with how long it was listened to), dates added, favorites, ratings, playlists and smart playlists as one file, and **Import from a File** merges a file exported by OnEum on another device. An export says "exported" once the file is written where you chose; if you cancel the save sheet, nothing is said. Songs are found by their folder and file name; songs that cannot be told apart because the same path occurs more than once are skipped and counted separately. Play counts are not added up (the higher one is kept), and an empty playlist comes over empty. An import takes in all of a file or none of it, so if a notice says it failed you can simply import again. Settings and what is pinned are not part of it, and music files are not changed.
- **Playback**: volume leveling (ReplayGain) and the analysis of songs without tags, shuffle by album, resuming long tracks, a shuffle that favors higher ratings, crossfade (songs that follow each other by themselves overlap for 2 to 10 seconds; songs of one album go on without a gap as before), playback speed (0.5× to 2× at the song's own pitch; while it is not 1× it is shown at the bottom of the player, and pressing those words sets 1× again), crossfeed, virtual speakers (on headphones, both ears hear the music as from speakers standing in front; each channel of a 5.1 or 7.1 file is heard from where its speaker stands; while on, they take the place of crossfeed), headphone correction (36 built-in profiles, correction files, profiles made on screen band by band, and **Profile Values → Show** to read the values of each band of the chosen profile), radio, memory playback.
- **Room Correction** (Settings → Playback → Room Correction, for speakers): a correction filter made by measuring your room and speakers (an impulse response file — WAV or FLAC, up to 6 seconds) is put in with **Import…** and applied to everything. The app keeps its own copy, and turns the filter down as a whole so that no frequency gets louder than it was. It can be switched off and on; leave it off for earphones.
- **Equalizer**: ten bands and presets. Double-tap a slider to return it to 0 dB.
- **General**: language and appearance (light · dark · system).
- **Shortcuts**: the list of the shortcuts of a keyboard (see "Keyboard").
- **About**: the version, the open source licenses, and **Save the Log**: it saves a copy of the records to look at when something goes wrong, where you want it (paths of files and folders are left out of the copy). If the app ever ended with an error, **Errors of Earlier Runs** is shown here. **Copy the Record** copies the version, that record, the warnings and errors of the log and the memory all at once: paste it when you report a problem. When the phone takes away the device the screen is drawn with, so that nothing more can be drawn, the app opens again by itself and goes on playing the song. **Memory** names the device the screen is drawn with and shows in numbers what the app holds of memory at the moment. The screen is drawn through Vulkan (through OpenGL ES only on a phone without Vulkan); there is no setting to choose it. **Privacy Policy** with **Open** shows, in the browser, the page that says that OnEum collects nothing and what leaves the device.

## Keyboard
A keyboard that is plugged into the phone or paired with it has these shortcuts.

- **Playback**: Space plays and pauses · Ctrl+→ / Ctrl+← next / previous song · Ctrl+Alt+→ / Ctrl+Alt+← five seconds on / back · Ctrl+Shift+. stops after the current song · Ctrl+B repeats a section (start → end → off) · Ctrl+↑ / Ctrl+↓ the app's volume · Ctrl+Shift+M mute · Ctrl+S shuffle · Ctrl+Shift+R repeat.
- **The song that is playing**: Ctrl+D favorite · Ctrl+I Song Info · Ctrl+L Show in Songs · Ctrl+Shift+F Show in Files.
- **Screens**: Ctrl+F search · Ctrl+U the queue · Ctrl+Shift+U the VU meters · Ctrl+E the equalizer · Ctrl+, Settings · Esc back.
- **Library**: Ctrl+O Open Music Files · Ctrl+Shift+O Add Folder · Ctrl+N new playlist · Ctrl+R Rescan.
- While text is being typed, Space and the arrow keys belong to the text. The keys do not choose songs in a list; the shortcuts about a song apply to the one that is playing.

## What differs from the Mac and Windows versions
- Android decides where the sound goes and at which sample rate. There is no choice of output device, no output at the song's sample rate and no exclusive output.
- There is no menu bar, and nothing can be dragged onto a window. The columns of a list cannot be chosen either (what they show is in Song Info). Show in Files does not point at a single file: it opens the folder the file is in.
- When an Apple Music library is imported, a Mac finds the songs by where their files are; on a phone they are elsewhere, so they are found by their folder and file name. Where the same folder and file name occur more than once, that song is skipped.
- TalkBack goes as far as swiping from item to item and double-tapping. Explore by touch and the frame around the item it is on are not there yet (see "TalkBack" above). There are no screens made for tablets.
