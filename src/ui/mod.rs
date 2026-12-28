//! The egui user interface. Layout and behaviour follow `docs/UX.md`.
//!
//! The UI thread only draws and handles input: it reads immutable snapshots of the
//! library and the player and sends commands. Decoding, scanning and image processing
//! happen on other threads.
/// The accessibility tree, flattened for TalkBack (Android only; tested everywhere).
#[cfg(any(target_os = "android", test))]
pub(crate) mod accessible;
mod art;
mod automation;
mod background;
mod backups;
mod correct;
mod dialogs;
mod duplicates;
mod equalizer;
mod guide;
#[cfg(any(target_os = "android", test))]
mod hardkeys;
mod icons;
mod keep;
mod keys;
mod lists;
mod markdown;
mod memory;
mod menubar;
mod meter;
#[cfg(test)]
mod monkey;
mod network;
mod network_folders;
mod panels;
mod phone;
mod player_bar;
mod relink;
pub mod renderer;
mod settings_window;
mod smart_editor;
mod spectrum;
mod stats_view;
pub mod theme;
mod touch;
mod widgets;

use crate::app::settings::{CorrectionEdit, MAX_PINS, Pin, RightPanel, Settings};
use crate::app::{self, Core};
use crate::audio::{OutputDeviceInfo, PlaybackErrorKind};
use crate::i18n::{Lang, Strings};
use crate::library::{Library, LibraryError, LibrarySnapshot, OpenReport, PlaylistInfo, SortKey};
use crate::model::{Track, TrackId};
use crate::platform::MenuAction;
use crate::platform::menu::AppMenu;
use crate::platform::responder::{self, EditAction};
use crate::platform::{HandedOut, PickKind, PickRequest, app_hooks, files, finder, window};
use crate::playback::{
    Command, Notice, PlayState, PlayerSnapshot, QueueItem, RepeatMode, SoundDevice, Sounds,
};
use art::ArtCache;
use dialogs::Dialog;
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How soon a move that waits for an open menu is looked at again (see
/// `settle_playback_move`).
const MENU_LOOK_AGAIN: Duration = Duration::from_millis(100);

/// Something acts on what is on screen: a menu is open (an egui one, or the menu bar
/// of a Mac), or a press on a control goes on (the pointer is down on it and can still
/// click or drag it). What is chosen in the menu, and what the press does when it is
/// let go, was asked of what was on screen when it began.
fn acted_on(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx)
        || crate::platform::menu::is_tracking()
        || ctx.egui_is_using_pointer()
}

const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "mp2", "mp1", "flac", "wav", "aif", "aiff", "m4a", "mp4", "m4b", "ogg", "oga", "opus",
    "wv", "ape", "dsf", "dff", "mka", "webm",
];
const PLAYLIST_EXTENSIONS: &[&str] = &["m3u8", "m3u"];
const VOLUME_STEP: f32 = 0.05;
/// How wide the mini player is (its height is the player bar's).
const MINI_WIDTH: f32 = 640.0;
/// The smallest the window can be made, in points: what its parts need beside one
/// another.
pub const LEAST_WINDOW: [f32; 2] = [760.0, 480.0];
/// The narrowest screen a phone's pages are laid out for, in points.
const NARROWEST_PHONE: f32 = 320.0;
/// How far the "skip ahead/back" commands move within a song.
const SEEK_STEP_MS: i64 = 5_000;
/// After a failed attempt to save the settings, how long until the next one.
const SETTINGS_RETRY: Duration = Duration::from_secs(10);
/// How long quitting waits for pending library edits and for the settings writer.
const QUIT_PATIENCE: Duration = Duration::from_secs(3);
/// The player thread answers within a fraction of a second, or a few seconds while an
/// output device switches its format. Silence for this long means it is stuck.
const PLAYER_STUCK_AFTER: Duration = Duration::from_secs(12);

/// How many songs "Play Songs Like This" puts after the song it was asked for.
const SIMILAR_SONGS: usize = 24;

/// What the central area shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Nav {
    Songs,
    Albums,
    Album(u64),
    Artists,
    Artist(String),
    Favorites,
    Recent,
    Playlist(i64),
    /// The genres named in the library's tags.
    Genres,
    /// Every song of one genre.
    Genre(String),
    /// The composers named in the library's tags.
    Composers,
    /// Every song of one composer.
    Composer(String),
    /// A smart playlist (a saved search), by its name.
    Smart(String),
    /// Every song in a folder and the folders inside it; the empty path stands for
    /// all music folders.
    Folder(std::path::PathBuf),
    /// Listening statistics and what the library is made of.
    Stats,
    /// The media servers of the network, and what the one that is open holds.
    Network,
}

impl Nav {
    /// The album `before` is `now` (their keys): the page of the one is that of the
    /// other.
    fn follow_album(&mut self, (before, now): (u64, u64)) {
        if *self == Self::Album(before) {
            *self = Self::Album(now);
        }
    }
}

/// The song that plays went from `from` to `to`, and what showed the song that played
/// when it changed waits to be moved on to `to` (see `OneumApp::settle_playback_move`).
#[derive(Debug, Clone, PartialEq)]
struct PlaybackMove {
    from: TrackId,
    to: TrackId,
    /// How many places the queue went (the next song: 1, the one before: -1; 0 when it
    /// cannot be told). Of a song that a list holds twice, it tells which copy plays.
    step: isize,
    /// The song Song Info showed when it was the one that played and gave way: it moves
    /// on (`from`, or a song in between when the song changed more than once).
    info: Option<TrackId>,
    /// The same for the phone's info sheet.
    sheet: Option<TrackId>,
    /// The song lists whose one selected row was the song that played when it gave way.
    /// What the listener chooses after that (Song Info, a row) is not moved: it was
    /// chosen of a song that no longer played.
    lists: Vec<Shown>,
    /// Noted while a menu of the menu bar was open: what is chosen in it was asked of
    /// the song before.
    in_menu: bool,
}

/// One song list's selected row, of `song`, the song that played and gave way.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    nav: Nav,
    key: u64,
    song: TrackId,
    /// How many places the queue had gone before `song` gave way (of the whole move).
    before: isize,
}

impl PlaybackMove {
    /// The song that plays went from `from` to `to`, the queue `step` places on, while
    /// Song Info showed `info_track`, the phone's info sheet showed `from` (`sheet`) or
    /// not, and the song lists had these `selections`. On a phone songs are chosen in a
    /// list to act on them, not to be shown: those stay (`phone`).
    fn new<'a>(
        from: TrackId,
        to: TrackId,
        step: isize,
        info_track: Option<TrackId>,
        sheet: bool,
        selections: impl IntoIterator<Item = (&'a Nav, &'a HashSet<u64>)>,
        phone: bool,
    ) -> Self {
        let lists = selections
            .into_iter()
            .filter(|(nav, selection)| !phone && nav.lists_songs() && selection.len() == 1)
            .filter_map(|(nav, selection)| {
                let key = *selection.iter().next()?;
                // A row of any other list than a playlist is its song: one that is not
                // `from` has nothing to move (and its list nothing to rebuild).
                (matches!(nav, Nav::Playlist(_)) || key == from as u64).then(|| Shown {
                    nav: nav.clone(),
                    key,
                    song: from,
                    before: 0,
                })
            })
            .collect();
        Self {
            from,
            to,
            step,
            info: (info_track == Some(from)).then_some(from),
            sheet: sheet.then_some(from),
            lists,
            in_menu: false,
        }
    }

    /// The song went on again (`more`: from the song this one went to) before the move
    /// was made: what showed the first one, and what showed the one in between when it
    /// gave way, moves on to the last.
    fn then(self, more: PlaybackMove) -> Self {
        let before = self.step;
        let mut lists = self.lists;
        lists.extend(more.lists.into_iter().map(|shown| Shown {
            before: shown.before + before,
            ..shown
        }));
        Self {
            from: self.from,
            to: more.to,
            step: self.step + more.step,
            info: self.info.or(more.info),
            sheet: self.sheet.or(more.sheet),
            lists,
            in_menu: self.in_menu || more.in_menu,
        }
    }

    /// What Song Info shows once the move is made, when it shows `info_track` now.
    fn info_after(&self, info_track: Option<TrackId>) -> Option<TrackId> {
        match info_track {
            Some(id) if Some(id) == self.info => Some(self.to),
            other => other,
        }
    }

    /// Song Info was asked for meanwhile: it shows what was asked for.
    fn chose_info(&mut self) {
        self.info = None;
    }

    /// A row of the list `nav` was chosen meanwhile: it stays as chosen.
    fn chose_in(&mut self, nav: &Nav) {
        self.lists.retain(|shown| &shown.nav != nav);
    }

    /// Whether the selected row of `shown`'s list is still the one it was (`selection`:
    /// that list's selection now).
    fn still_selected(shown: &Shown, selection: &HashSet<u64>) -> bool {
        selection.len() == 1 && selection.contains(&shown.key)
    }
}

/// The names songs are gathered under beside those of artists and albums: each kind has
/// a view that lists them, and a view of the songs of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum NameKind {
    Genre,
    Composer,
}

impl NameKind {
    fn icon(self) -> icons::Icon {
        match self {
            NameKind::Genre => icons::Icon::Tag,
            NameKind::Composer => icons::Icon::Pen,
        }
    }

    /// The view of the songs of `name`.
    fn nav_of(self, name: String) -> Nav {
        match self {
            NameKind::Genre => Nav::Genre(name),
            NameKind::Composer => Nav::Composer(name),
        }
    }

    fn pin_of(self, name: String) -> Pin {
        match self {
            NameKind::Genre => Pin::Genre(name),
            NameKind::Composer => Pin::Composer(name),
        }
    }
}

impl Nav {
    /// The kind of names the view lists, if it is a list of names.
    fn lists_names(&self) -> Option<NameKind> {
        match self {
            Nav::Genres => Some(NameKind::Genre),
            Nav::Composers => Some(NameKind::Composer),
            _ => None,
        }
    }

    /// The view is a list of songs, one row a song (not albums, artists or genres).
    fn lists_songs(&self) -> bool {
        matches!(
            self,
            Nav::Songs
                | Nav::Favorites
                | Nav::Recent
                | Nav::Album(_)
                | Nav::Playlist(_)
                | Nav::Genre(_)
                | Nav::Composer(_)
                | Nav::Smart(_)
                | Nav::Folder(_)
        )
    }
}

/// An optional column of the song lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnKind {
    Format,
    Year,
    Genre,
    Plays,
    Added,
    LastPlayed,
    Rating,
}

/// A name (of a genre, a composer) and how many songs carry it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NameEntry {
    name: String,
    songs: usize,
}

/// The names of one kind in the library, and the library generation they are of.
#[derive(Debug, Default)]
struct NameList {
    entries: Vec<NameEntry>,
    generation: Option<u64>,
}

/// The lists of names, each made when a view asks for it.
#[derive(Debug, Default)]
struct NameLists {
    genres: NameList,
    composers: NameList,
}

impl NameLists {
    fn of(&self, kind: NameKind) -> &[NameEntry] {
        match kind {
            NameKind::Genre => &self.genres.entries,
            NameKind::Composer => &self.composers.entries,
        }
    }
}

/// One row of a list: `key` identifies the row for selection (track id, playlist item
/// id, album key …), `idx` is an index into the snapshot's tracks/albums/artists: the
/// snapshot the row was built from, and no other (see [`ListState::rows_as_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    key: u64,
    idx: u32,
}

/// `(library generation, playlists generation, query, sort, which list of Listen Again)`
/// a row list was built from.
type RowsStamp = (
    u64,
    u64,
    String,
    Option<(SortKey, bool)>,
    Option<lists::Rediscover>,
);

/// Per-view state that survives switching views.
#[derive(Default)]
struct ListState {
    query: String,
    sort: Option<(SortKey, bool)>,
    /// The keys of the rows that are selected. (On a phone, while songs are chosen in
    /// a list that is searched, also rows the search does not show: see `unsearched`.)
    selection: HashSet<u64>,
    /// Row the keyboard cursor / shift-range starts from.
    anchor: Option<u64>,
    /// Row the keyboard cursor is on; a shift-range spans from `anchor` to here.
    cursor: Option<u64>,
    rows: Vec<Row>,
    /// All rows of the list, in the order it has, while `rows` are those a search
    /// found of them and songs are being chosen on a phone (see `ensure_rows`).
    unsearched: Option<Vec<Row>>,
    /// The state of the library `rows` was built from (its generation).
    rows_generation: Option<u64>,
    /// Inputs `rows` was built from: library generation, playlists generation, query, sort.
    built: Option<RowsStamp>,
    scroll_to: Option<usize>,
    total_ms: u64,
    /// Letters typed to jump to a song, and when the last one arrived.
    typeahead: String,
    typeahead_at: Option<Instant>,
    /// The rows' titles in the form typed letters are compared with (lower case, or
    /// the keys of the Korean letters), made at the first letter after the rows were
    /// built: not again for every letter, over every row.
    typeahead_forms: Option<(bool, Vec<String>)>,
}

impl ListState {
    /// The rows, for one who looks up their songs (albums, artists) in the library as
    /// it is at `generation`: none unless they were built from that very state of it.
    /// A row's `idx` is a place in the library it was built from; in the library as
    /// it is later, that place is another song's, or nobody's. (Where the list is
    /// drawn the rows are built first, see `ensure_rows`, and are read as they are.)
    fn rows_as_of(&self, generation: u64) -> Option<&[Row]> {
        (self.rows_generation == Some(generation)).then_some(&self.rows[..])
    }
}

/// Things decided while drawing that are carried out after the frame's borrows end.
enum Action {
    PlayTracks(Vec<TrackId>, usize),
    /// The song, and after it songs of the library that go with it.
    PlaySimilar(TrackId),
    PlayNext(Vec<TrackId>),
    Enqueue(Vec<TrackId>),
    AddToPlaylist(i64, Vec<TrackId>),
    NewPlaylistWith(Vec<TrackId>),
    SetFavorite(Vec<TrackId>, bool),
    /// Stars for these songs: 1 to 5, 0 for none.
    SetRating(Vec<TrackId>, u8),
    Reveal(TrackId),
    ShowInfo(TrackId),
    RemoveFromPlaylist(i64, Vec<i64>),
    MovePlaylistItems(i64, Vec<i64>, usize),
    RemoveFromLibrary(Vec<TrackId>),
    Go(Nav),
    Sort(SortKey),
    /// Show or hide an optional column of the song lists.
    ToggleColumn(ColumnKind),
    /// Rename a smart playlist (asks for the new name).
    RenameSmart(String),
    DeleteSmart(String),
    /// Open the editor for a new smart playlist.
    NewSmart,
    /// Open the window in which a missing song is linked to a file, on this song.
    RelinkMissing(TrackId),
    /// Open the window of the songs that are in the library more than once (on the
    /// group of this song, if it is in one).
    ShowDuplicates(Option<TrackId>),
    /// Open the window that corrects the album details of these songs.
    CorrectSongs(Vec<TrackId>),
    /// Put a smart playlist's search into the search field of the song list.
    EditSmart(String),
    /// Pin to the sidebar, or unpin if pinned.
    TogglePin(Pin),
}

/// What is being dragged out of a list: songs, and — when they come from a playlist view
/// — which playlist items they are, so that dropping inside the same list reorders it.
#[derive(Clone)]
struct DragTracks {
    tracks: Vec<TrackId>,
    playlist_items: Option<(i64, Vec<i64>)>,
}

/// Typing letters jumps to a song; the letters typed so far are forgotten after this.
const TYPEAHEAD_TIMEOUT: Duration = Duration::from_millis(1000);

/// Which list the list keys (arrows, Return, Delete, ⌘A) belong to: the one the user
/// last clicked in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum KeyPane {
    #[default]
    List,
    Queue,
}

/// A message shown in the strip above the player bar.
struct Toast {
    text: String,
    warning: bool,
    action: Option<(String, ToastAction)>,
    /// `None` stays until dismissed.
    expires: Option<Instant>,
}

#[derive(Clone)]
enum ToastAction {
    RetryOutput,
    OpenPlaybackSettings,
    /// Puts a playlist back the way it was before items were removed.
    RestorePlaylist(i64, Vec<TrackId>),
    /// Tries again to keep the links of folders that are linked for this run only.
    KeepLinks,
    /// Asks again for the music to bring in (files, or a folder), after some of it
    /// did not come: what is there already is not brought twice.
    ImportAgain {
        folder: bool,
    },
    /// Takes back a link the listener made between a missing song and a file.
    UndoRelink(std::sync::Arc<crate::library::relink::Relinked>),
    /// Takes back what was corrected of songs' album details.
    UndoCorrection(std::sync::Arc<correct::Done>),
}

/// Results of background work started by the UI.
enum AppEvent {
    FilesImported(Vec<TrackId>),
    PlaylistImported(Result<crate::library::M3uImport, LibraryError>),
    /// The files a missing song may have gone to were found.
    RelinkCandidates(TrackId, Vec<crate::library::relink::Candidate>),
    /// A missing song was linked to a file (or could not be).
    Relinked(Result<Box<crate::library::relink::Relinked>, LibraryError>),
    /// The songs that are in the library more than once were found.
    DuplicatesFound(crate::library::duplicates::Found),
    /// Songs' album details were corrected (or could not be).
    Corrected(Result<Box<crate::library::correct::Corrected>, LibraryError>),
    /// A correction was taken back (with the albums that are gone by that: their keys,
    /// and those of the albums their songs are on now), or could not be.
    CorrectionUndone(Arc<correct::Done>, Result<Vec<(u64, u64)>, LibraryError>),
    /// A copy was taken out of the library (or could not be).
    Folded(Result<Box<crate::library::relink::Relinked>, LibraryError>),
    /// A link was taken back (or could not be).
    RelinkUndone(
        Arc<crate::library::relink::Relinked>,
        Result<(), LibraryError>,
    ),
    /// A library edit (see `background.rs`) failed.
    EditFailed(LibraryError),
    /// The songs to play for [`Action::PlaySimilar`], and the count of `plays_asked` when
    /// they were asked for.
    PlaySimilar(u64, Vec<TrackId>),
    AddedToPlaylist {
        id: i64,
        count: usize,
    },
    /// Items (`removed`) were removed from a playlist that held `before`: offer to
    /// undo.
    RemovedFromPlaylist {
        id: i64,
        before: Vec<TrackId>,
        removed: Vec<i64>,
    },
    PlaylistCreated(i64),
    /// The settings file was written (or not): the generation handed to the writer.
    SettingsWritten(u64, std::io::Result<()>),
    /// The statistics page's figures were worked out.
    StatsReady(Box<stats_view::StatsData>),
    AppleImported(Result<crate::library::AppleImport, LibraryError>),
    /// The library's own data was written to a file, or could not be.
    DataExported(Option<crate::library::backup::DataExport>),
    /// Library data from a file was taken in, or could not be.
    DataImported(Result<crate::library::backup::DataImport, LibraryError>),
    /// A copy of the library was taken in (see `library::restore`).
    BroughtBack(Result<crate::library::backup::DataImport, LibraryError>),
    /// The file to show in the file manager was found (a CUE sheet's audio file).
    Reveal(PathBuf),
    /// A music folder was added.
    FolderAdded(PathBuf),
    /// Linked music folders were found at another place: where each was, and is.
    FoldersMoved(Vec<(PathBuf, PathBuf)>),
    /// A playlist was written to a file: how many entries, or that it could not be.
    PlaylistExported(Option<usize>),
    /// The log could not be written to the file the user is to keep.
    LogNotSaved,
    /// The outputs the system names.
    Devices(Vec<OutputDeviceInfo>),
    /// The user chose these in a file dialog that was shown for this.
    Picked(PickFor, Vec<PathBuf>),
}

/// Called before the music folders are read again at the listener's word: what was
/// linked on a drive that was plugged in since the app started can be read from here
/// on. A folder that is found at another place than it had is told as
/// [`AppEvent::FoldersMoved`].
fn reach_linked_folders(events: &Sender<AppEvent>) {
    let moved = files::reach_linked_folders();
    if !moved.is_empty() {
        let _ = events.send(AppEvent::FoldersMoved(moved));
    }
}

/// See `OneumApp::follow_folders`: where each folder was, and where it is.
fn follow_folders(library: &Library, moved: &[(PathBuf, PathBuf)]) {
    for (was, now) in moved {
        if let Err(error) = library.follow_folder(was, now) {
            tracing::warn!("a music folder that was moved cannot be followed: {error}");
            if let Err(error) = library.add_folder(now) {
                tracing::warn!("cannot add a linked folder at its new place: {error}");
            }
        }
    }
}

/// What a file dialog was shown for.
#[derive(Clone, Copy)]
enum PickFor {
    MusicFolder,
    /// On a phone: music to bring into the app's own folder.
    ImportMusic,
    Open,
    Correction,
    /// The impulse response of a room correction.
    Room,
    Playlist,
    AppleLibrary,
    /// Where to write the library's own data.
    ExportData,
    /// The library data to take in.
    ImportData,
    /// Where to write this playlist.
    ExportPlaylist(i64),
    /// Where to write a copy of the log.
    SaveLog,
}

impl PickFor {
    /// Whether an answer without a path (on a phone: something was chosen, and none
    /// of it could be read) is told as just that. The music that is brought in and
    /// the music folder have words of their own for it (see `OneumApp::picked`), and
    /// where a place to write to is asked for, nothing is read.
    fn tells_unread(self) -> bool {
        match self {
            Self::Open
            | Self::Correction
            | Self::Room
            | Self::Playlist
            | Self::AppleLibrary
            | Self::ImportData => true,
            Self::ImportMusic
            | Self::MusicFolder
            | Self::ExportData
            | Self::ExportPlaylist(_)
            | Self::SaveLog => false,
        }
    }
}

/// Requests from the menu bar that need the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiRequest {
    Settings,
    OpenFiles,
    AddFolder,
    NewPlaylist,
    NewSmartPlaylist,
    RelinkMissing,
    Duplicates,
    ImportPlaylist,
    Find,
    GoToCurrent,
    ToggleQueue,
    ToggleInfo,
    ToggleMeter,
    MiniPlayer,
    Equalizer,
    UserGuide,
    ToggleMute,
    PlaylistRename,
    PlaylistExport,
    PlaylistDelete,
    SongPlay,
    SongPlayNext,
    SongPlaySimilar,
    SongAddToQueue,
    SongToggleFavorite,
    SongShowInFinder,
    SongInfo,
    SongCorrect,
}

impl UiRequest {
    /// Whether the request is about the window: it opens something in it or changes
    /// what it shows. The others act on songs or on the volume and do their work
    /// without it. (Every request is named: one that is added has to be decided.)
    fn needs_window(self) -> bool {
        match self {
            Self::Settings
            | Self::OpenFiles
            | Self::AddFolder
            | Self::NewPlaylist
            | Self::NewSmartPlaylist
            | Self::RelinkMissing
            | Self::Duplicates
            | Self::ImportPlaylist
            | Self::Find
            | Self::GoToCurrent
            | Self::ToggleQueue
            | Self::ToggleInfo
            | Self::ToggleMeter
            | Self::MiniPlayer
            | Self::Equalizer
            | Self::UserGuide
            | Self::PlaylistRename
            | Self::PlaylistExport
            | Self::PlaylistDelete
            | Self::SongInfo
            | Self::SongCorrect => true,
            Self::ToggleMute
            | Self::SongPlay
            | Self::SongPlayNext
            | Self::SongPlaySimilar
            | Self::SongAddToQueue
            | Self::SongToggleFavorite
            | Self::SongShowInFinder => false,
        }
    }

    /// Whether the request is carried out, with a question or a form open over the
    /// window (`question_open`) or not. While one is open, what is about the window
    /// is not: it would open a second window over the question, replace it, or
    /// change what lies behind it, and the keys typed into the upper window were the
    /// answer to the one under it ("New Smart Playlist" over "Delete this
    /// playlist?": Return in the form's name deleted the playlist). What acts on
    /// songs or the volume goes on working.
    ///
    /// The one rule for every request, on a desk and on a phone: a request that is
    /// added is decided in [`Self::needs_window`].
    fn goes_ahead(self, question_open: bool) -> bool {
        !(question_open && self.needs_window())
    }
}

/// Timings reported by verification dumps (cost: a few `Instant` reads per frame).
#[derive(Default)]
struct Perf {
    /// Process start to the first UI frame.
    first_frame_ms: Option<f64>,
    /// CPU time of the UI pass (layout and input; excludes GPU presentation).
    last_frame_ms: f64,
    max_frame_ms: f64,
    frames: u64,
    /// Time of the most recent row-list rebuild (search, sort or library change).
    last_rows_build_ms: f64,
    max_rows_build_ms: f64,
}

pub struct OneumApp {
    perf: Perf,
    core: Arc<Core>,
    settings: Settings,
    saved_settings: Settings,
    lang: Lang,
    system_prefers_korean: bool,

    snapshot: Arc<LibrarySnapshot>,
    lib_generation: u64,
    /// Numbers counted over every song for a card of the settings, by the card's
    /// name, with the state of the library they were counted for (see `counted`).
    counts: HashMap<&'static str, (u64, [usize; 3])>,
    /// The tracks of media servers that the play queue names (not in `snapshot`: they
    /// are not part of the library), and the library's count of their changes.
    remote: Arc<HashMap<TrackId, Arc<Track>>>,
    remote_generation: u64,
    /// How often songs were asked for to take the place of the queue: the songs like one,
    /// which take a moment to find, are not played over what was asked for after them.
    plays_asked: u64,
    /// The media servers of the network and the folder that is open on one.
    network: network::Browser,
    /// Bumped by the library when a cover it could not deliver has been regenerated.
    art_generation: u64,
    playlists: Vec<PlaylistInfo>,
    playlists_generation: u64,
    player: PlayerSnapshot,
    last_notice_seq: u64,
    /// The player thread has not been heard from for [`PLAYER_STUCK_AFTER`].
    player_stuck: bool,
    scan_was_running: bool,
    announce_scan: bool,
    /// On a phone: what the music that was just brought in left out, told when the
    /// scan of it is through (in the place of the scan's own line).
    import_left_out: Option<crate::storage::files::BroughtIn>,
    /// Whether the music asked for last was a folder (see `ToastAction::ImportAgain`).
    import_was_folder: bool,
    scan_started_at: Option<Instant>,

    nav: Nav,
    history: Vec<Nav>,
    views: HashMap<Nav, ListState>,
    focus_search: bool,
    /// Whether the search field had keyboard focus at the end of the previous frame.
    search_had_focus: bool,
    /// A text field had the keyboard when this frame began. Keys that end text entry
    /// (Return, Escape) belong to that field for the whole frame, although the field
    /// gives up focus while handling them.
    typing: bool,
    /// The settings could not be written the last time it was tried (the listener
    /// has been told).
    settings_unsavable: bool,
    /// A menu of choices (a drop-down) was open in the frame before: Escape closes it,
    /// and nothing else.
    popup_was_open: bool,
    /// Whether the screen was wider than tall in the frame before, and until when
    /// the keyboard is kept away after it changed (an iPhone that is turned while
    /// its keyboard is up, see `ui`).
    #[cfg(target_os = "ios")]
    screen_was_wide: bool,
    #[cfg(target_os = "ios")]
    keyboard_away_until: Option<Instant>,
    /// A button or other control has keyboard focus (Tab navigation): Space, Return and
    /// the arrows are that control's, not the list's.
    widget_focused: bool,
    /// Which keys were pressed in this pass, as against held down (see `keys`).
    key_presses: keys::KeyPresses,
    key_pane: KeyPane,
    info_track: Option<TrackId>,
    /// The song that plays went on to another, and what showed the one before has not
    /// been moved on yet (see `settle_playback_move`).
    playback_moved: Option<PlaybackMove>,
    /// Queue panel selection (queue item ids) and drag state.
    queue_selection: HashSet<u64>,
    queue_anchor: Option<u64>,
    /// Keyboard cursor in the queue (a shift-range spans from the anchor to here).
    queue_cursor: Option<u64>,
    /// Item to select once a removal has gone through.
    queue_pending_selection: Option<u64>,
    queue_scroll_to_current: bool,
    /// Scroll to the current item even while the pointer is over the queue (panel opened).
    queue_scroll_forced: bool,
    /// Scroll offset and visible height of the queue list in the previous frame.
    queue_view: (f32, f32),
    /// Where the queue list was on screen in the previous frame.
    queue_rect: egui::Rect,
    /// The thumb of the seek bar while the pointer holds it (the player bar's, or the
    /// one of a phone's player), and in which song.
    seek_drag: Option<player_bar::SeekDrag>,
    /// A seek that was sent but is not yet reflected in the player snapshot:
    /// `(queue item, target seconds, when)`. The thumb stays there instead of jumping
    /// back, for as long as that item is the one that plays.
    seek_pending: Option<(u64, f64, Instant)>,
    last_settings_save: Instant,
    /// What earlier runs left of their errors (see `past_errors`): read once, when the
    /// About page first asks.
    past_errors: Option<Vec<String>>,

    art: ArtCache,
    /// Needles of the VU meter panel.
    meter: meter::MeterState,
    /// Columns of the spectrum display in the meter deck.
    spectrum: spectrum::Spectrum,
    /// The app icon shown in Settings ▸ About (decoded on first use).
    about_icon: Option<egui::TextureHandle>,
    /// The open source notices in Settings ▸ About are shown.
    licenses_shown: bool,
    /// What the file of the song in the info panel says beyond the library (on a
    /// phone: of the song whose lyrics are shown).
    extras: Option<panels::Extras>,
    /// The same for the song of the phone's Song Info sheet, which may be another
    /// one than the song whose lyrics are up behind it.
    info_extras: Option<panels::Extras>,
    /// A lookup of lyrics on the internet is out (one at a time).
    lyrics_busy: Arc<std::sync::atomic::AtomicBool>,
    /// Settings (where a correction is made on screen) was there in the frame before.
    editor_was_there: bool,
    /// Where lyrics are looked for on the internet, for a listener who switched that
    /// on, and where what was found is kept.
    lyrics_source: Arc<crate::library::online_lyrics::Source>,
    /// Which of the "listen again" lists is shown.
    rediscover: lists::Rediscover,
    /// The equalizer sheet is open.
    eq_open: bool,
    /// The correction profile that is being made or changed on screen (see
    /// `settings_window::correction_editor`).
    peq_edit: Option<CorrectionEdit>,
    /// The values of the chosen correction profile are shown under the correction card
    /// of Settings (`settings_window::correction_values`).
    correction_values_open: bool,
    /// The mini player is shown (the window is as small as the player bar and stays
    /// above other windows): the size the full window had, to go back to.
    mini: Option<egui::Vec2>,
    /// The zoom of the last pass, and the one the window's size was last fitted to
    /// (see `window_follows_zoom`; 0: none yet).
    zoom_seen: f32,
    /// The screen of the last pass.
    screen_seen: egui::Rect,
    zoom_fitted: f32,
    /// The mini player was asked for, or the full window again (done in the next
    /// frame, where the window can be told).
    mini_toggle: bool,
    /// The name being typed for a preset of the user's own.
    eq_name: String,
    /// Transient message.
    toast: Option<Toast>,
    /// Message that stays until dismissed or resolved (lost device, …). A transient
    /// message is shown in front of it for its few seconds and never replaces it.
    alert: Option<Toast>,
    dialog: Option<Dialog>,
    /// The dialog was on screen in the frame before: a key pressed in the frame that
    /// opened it (Return on the button that asked for it) is not an answer to it.
    dialog_shown: bool,
    /// The form that adds a network folder, while it is open.
    folder_form: Option<network_folders::FolderForm>,
    /// The editor of a smart playlist, while it is open.
    smart_editor: Option<smart_editor::SmartEditor>,
    /// Where the button of the notice that shows was drawn in the last frame (for
    /// verification: a script presses it where it is, whatever its words are).
    toast_button_at: Option<egui::Rect>,
    /// The window in which a missing song is linked to a file, while it is open.
    relink: Option<relink::RelinkWindow>,
    /// The window of the songs that are in the library more than once.
    duplicates: Option<duplicates::DuplicatesWindow>,
    /// The library's automatic copies, as the settings show them.
    backups: backups::Backups,
    /// Music of a network folder on its way to the device.
    keeping: keep::Keeping,
    /// The window that corrects songs' album details.
    correct: Option<correct::CorrectWindow>,
    /// The songs whose file is gone, and the library generation they are of.
    missing: (Option<u64>, Arc<[Arc<Track>]>),
    /// How many songs are missing, as of a library generation (see `missing_count`).
    missing_count: (Option<u64>, usize),
    /// The link the listener made last in this run, which can be taken back.
    last_relink: Option<Arc<crate::library::relink::Relinked>>,
    /// A link that is being taken back (its undo is out on the edit thread).
    undoing_relink: Option<Arc<crate::library::relink::Relinked>>,
    renaming: Option<(i64, String, bool)>,
    settings_open: bool,
    settings_tab: settings_window::Tab,
    /// The user guide sheet.
    guide_open: bool,
    /// Section of the guide to scroll to in the next frame (0 = the top).
    guide_jump: Option<usize>,
    /// The outputs the system named last; `None` until it has answered once.
    devices: Option<Vec<OutputDeviceInfo>>,
    /// The system is being asked for them (see `refresh_devices`).
    devices_asked: bool,
    devices_checked: Option<Instant>,
    /// The device the sound settings in force are for: the one the player said the
    /// sound goes to when it was last looked (see `follow_sound_device`).
    sound_device: Option<SoundDevice>,
    /// The sound settings of all devices as the player was last given them.
    sent_sounds: Sounds,
    /// The response of the room correction, read from its file: the same one
    /// wherever it is applied (see `playback::sound::same_room`).
    room_response: Option<Arc<crate::audio::room::Impulse>>,

    menu: Option<AppMenu>,
    /// What a menu command does, shared by the system menu and the menu bar in the window.
    menu_dispatch: Option<Arc<dyn Fn(MenuAction) + Send + Sync>>,
    /// The genres of the library, for the genre view (built when that view is shown).
    names: NameLists,
    /// The folders inside the open folder view: (folder, library generation, entries).
    folder_children: Option<(PathBuf, u64, Arc<Vec<lists::FolderEntry>>)>,
    /// The folder before (see `OneumApp::folder_entries_of`).
    folder_children_before: Option<(PathBuf, u64, Arc<Vec<lists::FolderEntry>>)>,
    stats_period: stats_view::Period,
    stats: Option<stats_view::StatsData>,
    /// The period whose statistics are being worked out.
    stats_pending: Option<stats_view::Period>,
    /// Verification runs: whether the menu bar took each `menukey` so far.
    menu_keys: Vec<bool>,
    /// Draw the menu bar inside the window (always where there is no system menu bar;
    /// `ONEUM_WINDOW_MENU` forces it elsewhere, to look at it).
    window_menu: bool,
    automation: Option<automation::Automation>,
    /// Lets go of a touch the system took away (see `touch`).
    touch_cancels: touch::TouchCancels,
    /// The input of a pass that showed nothing, which eframe gives again.
    given_again: touch::GivenAgain,
    /// A touch the system took is let go of in this pass: what the finger was in the
    /// middle of (pulling a page back or the player down, carrying a row, seeking) is
    /// given up, not done.
    touch_taken: bool,
    ui_requests: Arc<Mutex<Vec<UiRequest>>>,
    events_tx: Sender<AppEvent>,
    events_rx: Receiver<AppEvent>,
    /// The phone screens are shown (always on a phone; `ONEUM_PHONE` asks for them in
    /// a window on a desk, to work on them).
    phone_mode: bool,
    phone: phone::Phone,
    edits: background::Edits,
    settings_writer: background::SettingsWriter,
    /// Bumped for every version of the settings handed to the writer.
    settings_generation: u64,
    /// The newest version handed to the writer and not yet reported back.
    settings_in_flight: Option<(u64, Settings)>,
    shut_down: bool,
}

impl OneumApp {
    pub fn new(cc: &eframe::CreationContext<'_>, startup: app::Startup) -> Self {
        let app::Startup {
            core,
            settings,
            room_lost,
            room,
            open_report,
            lang,
            system_prefers_korean,
        } = startup;
        let ctx = cc.egui_ctx.clone();
        let phone_mode = crate::platform::PHONE
            || (automation::AVAILABLE && std::env::var_os("ONEUM_PHONE").is_some());
        theme::install(&ctx, phone_mode);
        // TalkBack is told the screen by the app itself (see the module).
        #[cfg(target_os = "android")]
        ctx.add_plugin(crate::platform::android::a11y::Bridge::default());
        theme::apply_choice(&ctx, settings.theme);
        // The zoom the listener left the window at (a desktop's keys for it).
        if !phone_mode && settings.zoom_percent != 100 {
            ctx.set_zoom_factor(f32::from(settings.zoom_percent) / 100.0);
        }

        // Nothing is drawn while the app is in the background (a phone); what changed
        // meanwhile is drawn when it comes back.
        let repaint_ctx = ctx.clone();
        core.set_repaint(move || {
            if crate::platform::lifecycle::in_foreground() {
                repaint_ctx.request_repaint();
            }
        });
        let bridge_ctx = ctx.clone();
        if !responder::install(move || bridge_ctx.request_repaint()) {
            tracing::warn!(
                "edit-menu bridge unavailable: copy/paste shortcuts may not reach text fields"
            );
        }
        if !app_hooks::install_now() {
            tracing::warn!("Finder open events are unavailable");
        }
        // The media controls of Windows belong to a window: it has to be known first.
        {
            use winit::raw_window_handle::HasWindowHandle;
            if let Ok(handle) = cc.window_handle() {
                window::remember_main_window(handle.as_raw());
            }
        }
        app::install_media_session(&core);

        let (events_tx, events_rx) = channel();
        let settings_writer = {
            let events = events_tx.clone();
            let core = core.clone();
            background::SettingsWriter::start(
                core.paths.settings_file(),
                move |generation, result| {
                    let _ = events.send(AppEvent::SettingsWritten(generation, result));
                    core.request_repaint();
                },
            )
        };
        let player = core.player.snapshot();
        // (A verification run knows no lyrics service until its script names one:
        // nothing of such a run is asked of the real one.)
        let lyrics_service = if cfg!(test) || std::env::var_os("ONEUM_SCRIPT").is_some() {
            crate::net::lyrics::NOWHERE
        } else {
            crate::net::lyrics::SERVICE
        };
        let lyrics_source = Arc::new(crate::library::online_lyrics::Source::new(
            &core.paths.cache_dir,
            lyrics_service,
        ));
        lyrics_source.set_allowed(settings.online_lyrics);
        let sent_sounds = settings.sounds(room.as_ref(), None);
        let keeping = keep::Keeping::new(&core.paths.kept_music_dir());
        let mut this = Self {
            perf: Perf::default(),
            art: ArtCache::new(core.library.clone(), ctx.clone()),
            meter: meter::MeterState::default(),
            spectrum: spectrum::Spectrum::default(),
            snapshot: core.library.snapshot(),
            lib_generation: core.library.generation(),
            counts: HashMap::new(),
            remote: core.library.remote_tracks(),
            remote_generation: core.library.remote_generation(),
            plays_asked: 0,
            network: network::Browser::new(ctx.clone()),
            art_generation: core.library.art_generation(),
            playlists: core.library.playlists(),
            playlists_generation: core.library.playlists_generation(),
            last_notice_seq: player.notice_seq,
            player_stuck: false,
            player,
            scan_was_running: false,
            announce_scan: false,
            import_left_out: None,
            import_was_folder: false,
            scan_started_at: None,
            nav: Nav::Songs,
            history: Vec::new(),
            views: HashMap::new(),
            focus_search: false,
            search_had_focus: false,
            typing: false,
            popup_was_open: false,
            #[cfg(target_os = "ios")]
            screen_was_wide: false,
            #[cfg(target_os = "ios")]
            keyboard_away_until: None,
            settings_unsavable: false,
            widget_focused: false,
            key_presses: keys::KeyPresses::default(),
            key_pane: KeyPane::List,
            info_track: None,
            playback_moved: None,
            queue_selection: HashSet::new(),
            queue_anchor: None,
            queue_cursor: None,
            queue_pending_selection: None,
            queue_scroll_to_current: true,
            queue_scroll_forced: true,
            queue_view: (0.0, 0.0),
            queue_rect: egui::Rect::NOTHING,
            seek_drag: None,
            seek_pending: None,
            last_settings_save: Instant::now(),
            past_errors: None,
            about_icon: None,
            licenses_shown: false,
            extras: None,
            info_extras: None,
            lyrics_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            editor_was_there: false,
            lyrics_source,
            rediscover: lists::Rediscover::default(),
            eq_open: false,
            peq_edit: None,
            correction_values_open: false,
            mini: None,
            zoom_seen: 0.0,
            screen_seen: egui::Rect::ZERO,
            zoom_fitted: 0.0,
            mini_toggle: false,
            eq_name: String::new(),
            toast: None,
            alert: None,
            dialog: None,
            dialog_shown: false,
            folder_form: None,
            smart_editor: None,
            toast_button_at: None,
            relink: None,
            duplicates: None,
            backups: backups::Backups::default(),
            keeping,
            correct: None,
            missing: (None, Arc::new([])),
            missing_count: (None, 0),
            last_relink: None,
            undoing_relink: None,
            renaming: None,
            settings_open: false,
            guide_open: false,
            guide_jump: None,
            settings_tab: settings_window::Tab::General,
            devices: None,
            devices_asked: false,
            devices_checked: None,
            sound_device: None,
            sent_sounds,
            room_response: room,
            menu: None,
            menu_dispatch: None,
            names: NameLists::default(),
            folder_children: None,
            folder_children_before: None,
            stats_period: stats_view::Period::default(),
            stats: None,
            stats_pending: None,
            menu_keys: Vec::new(),
            window_menu: crate::platform::MENU_IN_WINDOW
                || std::env::var_os("ONEUM_WINDOW_MENU").is_some(),
            automation: automation::Automation::from_env(),
            touch_cancels: touch::TouchCancels::default(),
            given_again: touch::GivenAgain::default(),
            touch_taken: false,
            ui_requests: Arc::new(Mutex::new(Vec::new())),
            events_tx,
            events_rx,
            phone_mode,
            phone: phone::Phone::new(),
            edits: background::Edits::start(),
            settings_writer,
            settings_generation: 0,
            settings_in_flight: None,
            shut_down: false,
            saved_settings: settings.clone(),
            settings,
            lang,
            system_prefers_korean,
            core,
        };
        this.install_menu(&ctx);
        report_open_problems(&mut this, &open_report);
        if room_lost {
            this.alert = Some(Toast {
                text: this.s().room_lost.into(),
                warning: true,
                action: None,
                expires: None,
            });
        }
        if let Some(state) = cc.wgpu_render_state.as_ref() {
            renderer::watch(state);
        }
        // A phone that ran out of memory left nothing that said what had grown.
        if cfg!(target_os = "android") {
            memory::watch();
        }
        this.after_relaunch();
        // The system made the screen anew while music played, which ended the run
        // before this one (Android): the music goes on.
        if app::relaunch::take_remade(&this.core.paths.data_dir, app::relaunch::now()) {
            tracing::info!("started again after the screen was made anew: playing on");
            this.core.player.send(Command::Play);
        }
        this
    }

    /// A run that the one before started because it could not go on (see
    /// [`Self::graphics_lost`]): it says so, and the music goes on where it was.
    fn after_relaunch(&mut self) {
        let dir = &self.core.paths.data_dir;
        let Some(note) = app::relaunch::read(dir) else {
            return;
        };
        if note.taken || !note.recent(app::relaunch::now()) {
            return;
        }
        let taken = app::relaunch::Note {
            taken: true,
            ..note
        };
        if let Err(error) = app::relaunch::write(dir, taken) {
            tracing::warn!("the note of the new start cannot be kept: {error}");
        }
        tracing::info!(
            playing = note.playing,
            "graphics: started anew after the device was lost"
        );
        if note.playing {
            self.core.player.send(Command::Play);
        }
        self.warn_toast(self.s().graphics_restarted);
    }

    /// The device the window is drawn with is gone ([`renderer::watch`]). Nothing can
    /// be drawn any more, in this process for good: the frame that would follow ends
    /// the app inside the UI library, without saving anything. So this one does not
    /// follow. What the app keeps is saved, and on Android the app is opened again in
    /// a new process, where the music goes on; elsewhere a message says what happened.
    /// Does not return.
    fn graphics_lost(&mut self) -> ! {
        let playing = sounding(self.player.state);
        tracing::error!(
            playing,
            "graphics: nothing can be drawn any more; ending this run"
        );
        // What was held of memory when it happened: the usual reason on a phone.
        tracing::error!("memory: {}", memory::read());
        #[cfg(target_os = "android")]
        {
            start_anew_after_loss(&self.core.paths.data_dir, playing, self.s());
            self.shutdown();
            crate::platform::android::exit_now();
        }
        #[cfg(not(target_os = "android"))]
        {
            self.shutdown();
            crate::platform::fatal_alert(self.s().graphics_lost_title, self.s().graphics_lost_body);
            std::process::exit(1);
        }
    }

    fn s(&self) -> &'static Strings {
        self.lang.strings()
    }

    fn install_menu(&mut self, ctx: &egui::Context) {
        self.menu = None; // remove the old menu first (language change)
        let player = self.core.player.clone();
        let library = self.core.library.clone();
        let events = self.events_tx.clone();
        let requests = self.ui_requests.clone();
        let ctx = ctx.clone();
        let dispatch: Arc<dyn Fn(MenuAction) + Send + Sync> = Arc::new(move |action| {
            // Playback commands work even while the window is hidden; everything else
            // needs the window, so it is brought back first.
            let request = match action {
                MenuAction::PlayPause => return player.send(Command::TogglePlayPause),
                MenuAction::Next => return player.send(Command::Next),
                MenuAction::Previous => return player.send(Command::Previous),
                MenuAction::SeekForward => {
                    return player.send(Command::SeekRelative(SEEK_STEP_MS));
                }
                MenuAction::SeekBack => return player.send(Command::SeekRelative(-SEEK_STEP_MS)),
                MenuAction::StopAfterCurrent => {
                    let on = player.snapshot().stop_after_current;
                    return player.send(Command::SetStopAfterCurrent(!on));
                }
                MenuAction::RepeatSection => return player.send(Command::MarkSection),
                MenuAction::SleepTimer(minutes) => {
                    let after = (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60));
                    return player.send(Command::SetSleepTimer(after));
                }
                MenuAction::VolumeUp => {
                    return player.send(Command::SetVolume(player.snapshot().volume + VOLUME_STEP));
                }
                MenuAction::VolumeDown => {
                    return player.send(Command::SetVolume(player.snapshot().volume - VOLUME_STEP));
                }
                MenuAction::ToggleShuffle => {
                    return player.send(Command::SetShuffle(!player.snapshot().shuffle));
                }
                MenuAction::CycleRepeat => {
                    return player.send(Command::SetRepeat(next_repeat(player.snapshot().repeat)));
                }
                MenuAction::Rescan => {
                    reach_linked_folders(&events);
                    return library.rescan();
                }
                MenuAction::ShowMainWindow => return window::show_main_window(),
                MenuAction::Settings => UiRequest::Settings,
                MenuAction::OpenFiles => UiRequest::OpenFiles,
                MenuAction::AddFolder => UiRequest::AddFolder,
                MenuAction::NewPlaylist => UiRequest::NewPlaylist,
                MenuAction::NewSmartPlaylist => UiRequest::NewSmartPlaylist,
                MenuAction::RelinkMissing => UiRequest::RelinkMissing,
                MenuAction::Duplicates => UiRequest::Duplicates,
                MenuAction::SongCorrect => UiRequest::SongCorrect,
                MenuAction::ImportPlaylist => UiRequest::ImportPlaylist,
                MenuAction::Find => UiRequest::Find,
                MenuAction::GoToCurrent => UiRequest::GoToCurrent,
                MenuAction::ToggleQueue => UiRequest::ToggleQueue,
                MenuAction::ToggleInfo => UiRequest::ToggleInfo,
                MenuAction::ToggleMeter => UiRequest::ToggleMeter,
                MenuAction::MiniPlayer => UiRequest::MiniPlayer,
                MenuAction::Equalizer => UiRequest::Equalizer,
                MenuAction::UserGuide => UiRequest::UserGuide,
                MenuAction::ToggleMute => UiRequest::ToggleMute,
                MenuAction::PlaylistRename => UiRequest::PlaylistRename,
                MenuAction::PlaylistExport => UiRequest::PlaylistExport,
                MenuAction::PlaylistDelete => UiRequest::PlaylistDelete,
                MenuAction::SongPlay => UiRequest::SongPlay,
                MenuAction::SongPlayNext => UiRequest::SongPlayNext,
                MenuAction::SongPlaySimilar => UiRequest::SongPlaySimilar,
                MenuAction::SongAddToQueue => UiRequest::SongAddToQueue,
                MenuAction::SongToggleFavorite => UiRequest::SongToggleFavorite,
                MenuAction::SongShowInFinder => UiRequest::SongShowInFinder,
                MenuAction::SongInfo => UiRequest::SongInfo,
            };
            // Commands that act on songs or the volume do their work without the window;
            // bringing a hidden window back for them would be an unwanted side effect.
            let needs_window = request.needs_window();
            if let Ok(mut queue) = requests.lock() {
                queue.push(request);
            }
            if needs_window {
                window::show_main_window();
            }
            ctx.request_repaint();
        });
        self.menu_dispatch = Some(dispatch.clone());
        // (The tests that drive the app are on no main thread, where menus are made: they
        // call `menu_dispatch`.)
        if !cfg!(test) {
            self.menu = AppMenu::install(self.s(), app::VERSION, move |action| dispatch(action));
        }
    }

    // ----- state synchronisation ------------------------------------------------------

    /// The songs of the library as they are now, with the pages of albums that are
    /// others now. (Whoever acts on what a change of the library made of them asks for
    /// this first: the word that it is made may come before the next pass.)
    fn sync_songs(&mut self) {
        let generation = self.core.library.generation();
        if generation == self.lib_generation {
            return;
        }
        self.lib_generation = generation;
        let gone;
        (self.snapshot, gone) = self.core.library.take_snapshot();
        for album in gone {
            let moved = (album.before, album.now);
            // The pins of what the listener corrected follow in `corrected`, which
            // notes how they were.
            if !album.corrected {
                // (The changed settings are saved as any other change of them.)
                self.settings.follow_album_keys(&[moved]);
            }
            self.album_pages_follow(moved);
        }
        // (The songs whose file is gone are listed when the window that links
        // them asks: see `missing_songs`.)
        self.art.library_changed();
    }

    /// Everything that must keep working while the window is hidden or covered:
    /// library and player state, results of background work, Finder and menu requests,
    /// and the close button. Called for every pass, with or without a UI.
    fn sync(&mut self, ctx: &egui::Context) {
        self.sync_songs();
        let remote_generation = self.core.library.remote_generation();
        if remote_generation != self.remote_generation {
            self.remote_generation = remote_generation;
            self.remote = self.core.library.remote_tracks();
        }
        self.sync_network();
        self.sync_keeping();
        let art_generation = self.core.library.art_generation();
        if art_generation != self.art_generation {
            // Covers that were missing a moment ago exist again: ask for them once more.
            self.art_generation = art_generation;
            self.art.library_changed();
        }
        let playlists_generation = self.core.library.playlists_generation();
        if playlists_generation != self.playlists_generation {
            self.playlists_generation = playlists_generation;
            self.playlists = self.core.library.playlists();
            if let Nav::Playlist(id) = self.nav
                && !self.playlists.iter().any(|p| p.id == id)
            {
                self.go(Nav::Songs);
                self.history.clear();
            }
            // (Nor is a playlist that is gone one to go back to: the Back button is
            // there while there is something to go back to. See `back_from`.)
            self.history
                .retain(|nav| still_there(nav, &self.settings.smart_playlists, &self.playlists));
        }
        let (previous, previous_index) = (self.player.current, self.player.queue_index);
        self.player = self.core.player.snapshot();
        self.follow_sound_device();
        self.send_sounds();
        if self.player.current.map(|c| c.item_id) != previous.map(|c| c.item_id) {
            self.queue_scroll_to_current = true;
            // What showed the song that played moves on to the one that plays now:
            // noted now, as it is now, and done once nothing acts on it any more
            // (`settle_playback_move`). When nothing plays any more, what was noted
            // still moves on, to the song that played last.
            if let (Some(before), Some(now)) = (previous, self.player.current) {
                let step = match (previous_index, self.player.queue_index) {
                    (Some(was), Some(is)) => is as isize - was as isize,
                    _ => 0,
                };
                let more = self.playback_move(before.track_id, now.track_id, step);
                self.playback_moved = Some(match self.playback_moved.take() {
                    Some(moved) => moved.then(more),
                    None => more,
                });
            }
        }
        if self.player.notice_seq != self.last_notice_seq {
            self.last_notice_seq = self.player.notice_seq;
            if let Some(notice) = self.player.notice.clone() {
                self.show_notice(&notice);
            }
        }
        // A player thread that has gone silent is stuck in a call that does not return,
        // in practice a device driver that has hung. Nothing can be done about that
        // from here except telling the user why nothing reacts any more.
        let silent = self.core.player.unresponsive_for();
        if silent >= PLAYER_STUCK_AFTER {
            if !self.player_stuck {
                self.player_stuck = true;
                tracing::error!("the player thread has not responded for {silent:?}");
                self.alert = Some(Toast {
                    text: self.s().notice_player_stuck.into(),
                    warning: true,
                    action: None,
                    expires: None,
                });
            }
        } else if self.player_stuck {
            self.player_stuck = false;
            let ours = self.s().notice_player_stuck;
            if self.alert.as_ref().is_some_and(|t| t.text == ours) {
                self.alert = None;
            }
        }
        if silent >= Duration::from_secs(1) {
            // Keep looking: nothing else would redraw a window nobody touches.
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        // A lost-device message is obsolete once playback is running again.
        if !self.player.device_lost
            && self
                .alert
                .as_ref()
                .is_some_and(|t| matches!(t.action, Some((_, ToastAction::RetryOutput))))
            && self.player.state == PlayState::Playing
        {
            self.alert = None;
        }

        let scan = self.core.library.scan_status();
        // Only scans the user asked for are announced; background rescans stay quiet.
        if self.scan_was_running && !scan.running && std::mem::take(&mut self.announce_scan) {
            // A folder macOS refuses to let us read (Downloads, Documents, Desktop and
            // external volumes need the user's consent) looks like an empty folder.
            let denied = self.core.library.roots().into_iter().any(|root| {
                root.track_count == 0
                    && std::fs::read_dir(&root.path)
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            });
            if denied {
                self.alert = Some(Toast {
                    text: phone::folder_denied_words(
                        self.s(),
                        crate::platform::PHONE,
                        crate::platform::STORAGE_NEEDS_ACCESS,
                    )
                    .into(),
                    warning: true,
                    action: None,
                    expires: None,
                });
            } else if let Some(told) = self.import_left_out.take() {
                self.tell_left_out(&told, true);
            } else {
                let text =
                    self.lang
                        .scan_finished(self.snapshot.len(), scan.unsupported, scan.errors);
                self.info_toast(text);
            }
        }
        // A scan that finds nothing for a long time is most likely blocked on the
        // system's consent prompt; say so instead of spinning silently.
        if scan.running && !self.scan_was_running {
            self.scan_started_at = Some(Instant::now());
        }
        if !scan.running {
            self.scan_started_at = None;
        }
        if scan.running
            && scan.files_found == 0
            && self.toast.is_none()
            && self
                .scan_started_at
                .is_some_and(|t| t.elapsed() > Duration::from_secs(4))
        {
            self.toast = Some(Toast {
                text: phone::scan_waiting_words(self.s(), crate::platform::PHONE).into(),
                warning: false,
                action: None,
                expires: Some(Instant::now() + Duration::from_secs(20)),
            });
            self.scan_started_at = None;
        }
        self.scan_was_running = scan.running;

        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                AppEvent::FilesImported(ids) if ids.is_empty() => {
                    self.warn_toast(self.s().notice_no_playable_files)
                }
                AppEvent::Reveal(path) => {
                    self.reveal_path(&path);
                }
                AppEvent::FolderAdded(path) => {
                    self.announce_scan = true;
                    let name = path.file_name().map_or_else(
                        || path.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    self.info_toast(self.lang.folder_added(&name));
                }
                AppEvent::FoldersMoved(moved) => self.follow_folders(moved),
                AppEvent::PlaylistExported(Some(count)) => {
                    self.info_toast(self.lang.playlist_exported(count));
                }
                AppEvent::PlaylistExported(None) => {
                    self.warn_toast(self.s().notice_export_failed);
                }
                AppEvent::LogNotSaved => self.warn_toast(self.s().notice_log_failed),
                AppEvent::Picked(purpose, paths) => self.picked(purpose, paths),
                AppEvent::FilesImported(ids) => {
                    self.plays_asked += 1;
                    self.core.player.send(Command::PlayTracks {
                        tracks: ids,
                        start_index: 0,
                    });
                }
                AppEvent::PlaylistImported(Ok(result)) => {
                    let text = self.lang.playlist_import_result(
                        &result.name,
                        result.matched,
                        result.missing.len(),
                        result.stopped_at,
                    );
                    // (A list that is not whole is a warning, and stays longer.)
                    if result.stopped_at.is_some() {
                        self.warn_toast(text);
                    } else {
                        self.info_toast(text);
                    }
                    self.playlists_generation = self.core.library.playlists_generation();
                    self.playlists = self.core.library.playlists();
                    self.go(Nav::Playlist(result.playlist_id));
                }
                AppEvent::RelinkCandidates(song, found) => self.relink_found(song, found),
                AppEvent::Relinked(Ok(linked)) => self.relinked(*linked),
                AppEvent::Relinked(Err(error)) => self.relink_failed(&error),
                AppEvent::RelinkUndone(linked, done) => self.relink_undone(linked, done),
                AppEvent::DuplicatesFound(found) => self.duplicates_found(found),
                AppEvent::Folded(Ok(folded)) => self.copy_folded(*folded),
                AppEvent::Folded(Err(error)) => self.fold_failed(&error),
                AppEvent::Corrected(Ok(done)) => self.corrected(*done),
                AppEvent::Corrected(Err(error)) => self.correct_failed(&error),
                AppEvent::CorrectionUndone(done, result) => self.correction_undone(done, result),
                AppEvent::PlaylistImported(Err(error)) => {
                    tracing::warn!("playlist import failed: {error}");
                    self.warn_toast(self.s().notice_import_failed);
                }
                AppEvent::EditFailed(error) => self.edit_error_toast(&error),
                AppEvent::PlaySimilar(asked, tracks) => {
                    if asked == self.plays_asked {
                        self.apply(Action::PlayTracks(tracks, 0));
                    }
                }
                AppEvent::AddedToPlaylist { id, count } => {
                    let name = self
                        .core
                        .library
                        .playlists()
                        .into_iter()
                        .find(|p| p.id == id)
                        .map(|p| p.name)
                        .unwrap_or_default();
                    self.info_toast(self.lang.added_to_playlist(count, &name));
                }
                AppEvent::RemovedFromPlaylist {
                    id,
                    before,
                    removed,
                } => {
                    let s = self.s();
                    self.toast = Some(Toast {
                        text: s.notice_removed_from_playlist.into(),
                        warning: false,
                        action: Some((s.undo.into(), ToastAction::RestorePlaylist(id, before))),
                        expires: Some(Instant::now() + Duration::from_secs(8)),
                    });
                    // The rows that went are not selected any more. What was selected
                    // since they were asked to go stays selected. (Each row that
                    // went is looked up once: a long playlist emptied at a stroke is
                    // not gone through once for every row that is selected.)
                    if let Some(state) = self.views.get_mut(&Nav::Playlist(id)) {
                        for item in &removed {
                            state.selection.remove(&(*item as u64));
                        }
                    }
                }
                AppEvent::PlaylistCreated(id) => {
                    self.playlists_generation = self.core.library.playlists_generation();
                    self.playlists = self.core.library.playlists();
                    self.go(Nav::Playlist(id));
                }
                AppEvent::SettingsWritten(generation, result) => {
                    self.settings_written(generation, result);
                }
                AppEvent::StatsReady(data) => self.stats_ready(data),
                AppEvent::Devices(devices) => {
                    self.devices = Some(devices);
                    self.devices_asked = false;
                    self.devices_checked = Some(Instant::now());
                }
                AppEvent::AppleImported(Ok(result)) => {
                    self.info_toast(self.lang.apple_import_result(
                        result.matched,
                        result.unmatched,
                        result.playlists,
                    ));
                    self.playlists_generation = self.core.library.playlists_generation();
                    self.playlists = self.core.library.playlists();
                }
                AppEvent::AppleImported(Err(error)) => {
                    tracing::warn!("Apple Music import failed: {error}");
                    self.warn_toast(self.s().notice_apple_import_failed);
                }
                AppEvent::DataExported(Some(written)) => {
                    self.info_toast(self.lang.data_exported(written.songs, written.playlists));
                }
                AppEvent::DataExported(None) => {
                    self.warn_toast(self.s().notice_data_export_failed);
                }
                AppEvent::DataImported(Ok(result)) => {
                    let searches = self.data_came_in(&result);
                    self.info_toast(self.lang.data_import_result(&result, searches));
                }
                AppEvent::BroughtBack(result) => self.brought_back(result),
                AppEvent::DataImported(Err(error)) => {
                    tracing::warn!("library data import failed: {error}");
                    self.warn_toast(if crate::library::backup::is_of_a_later_version(&error) {
                        self.s().notice_data_import_newer
                    } else {
                        self.s().notice_data_import_failed
                    });
                }
            }
        }
        #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
        let mut opened = app_hooks::take_opened_paths();
        // On Android what comes this way is what another app asked to have opened:
        // a file to play. A folder named there is not taken for a music folder (the
        // Java side passes none on; music folders are added in the settings).
        #[cfg(target_os = "android")]
        opened.retain(|path| !path.is_dir());
        if !opened.is_empty() {
            self.open_paths(opened);
        }
        // Another app handed something over, and none of it could be read.
        #[cfg(any(target_os = "ios", target_os = "android"))]
        if app_hooks::take_unread() {
            self.tell_unread();
        }
        // While the window shows nothing, no pass draws to make the move at its end.
        if !ctx
            .input(|input| input.viewport().visible())
            .unwrap_or(true)
        {
            self.settle_unseen_playback_move(ctx);
        }
        self.handle_requests();
        // Closing the window hides it; the app keeps running and playing (docs/UX.md).
        // Where there is no Dock to bring it back from, closing the window quits.
        if ctx.input(|i| i.viewport().close_requested()) {
            self.persist_settings();
            if crate::platform::CLOSE_HIDES_WINDOW {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                window::hide_main_window();
            }
        }
    }

    /// The part of the per-frame bookkeeping that needs a visible frame's input.
    fn sync_frame(&mut self, ctx: &egui::Context) {
        self.art.begin_frame(ctx);
        // Which keys are pressed in this pass, and which only held (before any of
        // the pass asks).
        let frame = ctx.cumulative_frame_nr();
        ctx.input_mut(|input| self.key_presses.begin_pass(frame, input));
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.open_paths(dropped);
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|t| t.expires.is_some_and(|e| Instant::now() >= e))
        {
            self.toast = None;
        }
        if self.settings.right_panel != RightPanel::Queue {
            self.key_pane = KeyPane::List;
        }
    }

    /// Tracks the menu's "Song" commands act on: the selection of the list that has the
    /// keys, in display order, and the row the keyboard cursor is on.
    fn selected_tracks(&mut self) -> (Vec<TrackId>, Option<TrackId>) {
        if self.key_pane == KeyPane::Queue {
            let tracks: Vec<TrackId> = self
                .player
                .queue
                .iter()
                .filter(|q| self.queue_selection.contains(&q.id))
                .map(|q| q.track)
                .collect();
            let focus = self
                .queue_anchor
                .and_then(|a| self.player.queue.iter().find(|q| q.id == a))
                .map(|q| q.track)
                .or(tracks.first().copied());
            return (tracks, focus);
        }
        self.selected_songs()
    }

    /// A "Song" menu command. Without a selection it applies to the playing track (as
    /// shown: see `song_without_selection`).
    fn song_command(&mut self, request: UiRequest) {
        // A song of the queue is played where it is in it, as with Return and with the
        // queue's own menu. (Played as songs of a list are, it took the place of the
        // whole queue, and there is no way back from that.)
        if request == UiRequest::SongPlay && self.key_pane == KeyPane::Queue {
            let current = self.player.current.map(|current| current.item_id);
            let item = queue_item_to_play(&self.player.queue, &self.queue_selection, current);
            if let Some(item) = item {
                self.core.player.send(Command::JumpTo(item));
            }
            return;
        }
        let (mut tracks, mut focus) = self.selected_tracks();
        if tracks.is_empty()
            && let Some(current) = self.song_without_selection()
        {
            tracks.push(current);
            focus = Some(current);
        }
        let Some(focus) = focus.or(tracks.first().copied()) else {
            return;
        };
        let action = match request {
            UiRequest::SongPlay => Action::PlayTracks(tracks, 0),
            UiRequest::SongPlayNext => Action::PlayNext(tracks),
            UiRequest::SongPlaySimilar => Action::PlaySimilar(focus),
            UiRequest::SongAddToQueue => Action::Enqueue(tracks),
            UiRequest::SongToggleFavorite => {
                let favorite = self.snapshot.get(focus).is_some_and(|t| t.favorite);
                Action::SetFavorite(tracks, !favorite)
            }
            UiRequest::SongShowInFinder => Action::Reveal(focus),
            UiRequest::SongInfo => Action::ShowInfo(focus),
            UiRequest::SongCorrect => Action::CorrectSongs(tracks),
            _ => return,
        };
        if request == UiRequest::SongInfo {
            self.leave_mini();
        }
        self.apply(action);
    }

    /// Undoes "remove from playlist": the playlist gets its previous contents back, in
    /// one step (if that fails, it keeps what it has).
    fn restore_playlist(&mut self, id: i64, tracks: Vec<TrackId>) {
        self.edit(move |library| {
            library
                .replace_playlist_items(id, &tracks)
                .err()
                .map(AppEvent::EditFailed)
        });
    }

    /// Plays `song`, and after it songs of the library that go with it. (A song of a media
    /// server is not of the library, and has no such songs.)
    fn play_similar(&mut self, song: TrackId) {
        if self.snapshot.get(song).is_none() {
            return;
        }
        self.plays_asked += 1;
        let asked = self.plays_asked;
        let core = self.core.clone();
        let events = self.events_tx.clone();
        // They are looked for among all songs: not in a frame, and not behind the edits,
        // which may be waiting for a scan to give the database free.
        let started = std::thread::Builder::new()
            .name("oneum-similar".into())
            .spawn(move || {
                let mut tracks = vec![song];
                tracks.extend(core.library.radio_picks(song, &[song], SIMILAR_SONGS));
                let _ = events.send(AppEvent::PlaySimilar(asked, tracks));
                core.request_repaint();
            });
        if let Err(error) = started {
            tracing::warn!("no thread to look for similar songs: {error}");
        }
    }

    /// Three numbers that `count` makes of the library's songs, counted anew only
    /// when the library has changed since they were last counted under `name`.
    pub(super) fn counted(
        &mut self,
        name: &'static str,
        count: impl FnOnce(&LibrarySnapshot) -> [usize; 3],
    ) -> [usize; 3] {
        let generation = self.lib_generation;
        match self.counts.get(name) {
            Some((at, numbers)) if *at == generation => *numbers,
            _ => {
                let numbers = count(&self.snapshot);
                self.counts.insert(name, (generation, numbers));
                numbers
            }
        }
    }

    /// Runs a library edit on the edit thread (see `background.rs`), after the ones
    /// before it. The event it returns, if any, is handled in a later frame.
    fn edit(&self, job: impl FnOnce(&Library) -> Option<AppEvent> + Send + 'static) {
        let library = self.core.library.clone();
        let core = self.core.clone();
        let events = self.events_tx.clone();
        self.edits.run(move || {
            if let Some(event) = job(&library) {
                let _ = events.send(event);
                core.request_repaint();
            }
        });
    }

    /// A failed library edit: what could not be done, or that it could not be saved.
    fn edit_error_toast(&mut self, error: &LibraryError) {
        match error {
            LibraryError::Db(_) | LibraryError::Io(_) => {
                tracing::warn!("a library edit could not be saved: {error}");
                self.warn_toast(self.s().notice_not_saved);
            }
            _ => self.library_error_toast(error),
        }
    }

    fn toggle_mute(&mut self) {
        let volume = self.player.volume;
        if volume > 0.001 {
            self.settings.volume_before_mute = Some(volume);
            self.core.player.send(Command::SetVolume(0.0));
        } else {
            let restore = self
                .settings
                .volume_before_mute
                .filter(|v| v.is_finite() && *v > 0.001)
                .unwrap_or(0.8);
            self.core.player.send(Command::SetVolume(restore.min(1.0)));
        }
    }

    fn handle_request(&mut self, request: UiRequest) {
        // A question or a form is open over the window (on a desk and on a phone
        // alike): what is about the window is not done behind it or over it. See
        // `UiRequest::goes_ahead`.
        if !request.goes_ahead(self.dialog.is_some() || self.form_open()) {
            return;
        }
        if self.phone_mode {
            return self.phone_request(request);
        }
        match request {
            UiRequest::Settings => self.open_settings(),
            UiRequest::OpenFiles => self.pick_files(),
            UiRequest::AddFolder => self.pick_folder(),
            UiRequest::NewPlaylist => {
                self.dialog = Some(Dialog::new_playlist(self.s().untitled_playlist, Vec::new()))
            }
            UiRequest::NewSmartPlaylist => self.open_smart_editor(None),
            UiRequest::RelinkMissing => self.open_relink(None),
            UiRequest::Duplicates => self.open_duplicates(None),
            UiRequest::ImportPlaylist => self.pick_playlist_to_import(),
            // (Not behind a sheet that is open over the window, as not behind a question
            // or a form: the keyboard would go to the search field under it, and what
            // is typed with it.)
            UiRequest::Find => {
                if !self.sheet_open() {
                    self.focus_search = true;
                    // The mini player has no search field: the whole window comes
                    // back for it, as for everything else that needs it. (Left to
                    // wait, the search field took the keyboard whenever the whole
                    // window was next shown.)
                    self.leave_mini();
                }
            }
            UiRequest::GoToCurrent => self.go_to_current(),
            UiRequest::ToggleQueue => self.toggle_right_panel(RightPanel::Queue),
            UiRequest::ToggleInfo => self.toggle_right_panel(RightPanel::Info),
            UiRequest::ToggleMeter => {
                // (From the mini player it is asked for to be seen, as the panels are:
                // see `panel_after`.)
                self.settings.show_meter = self.mini.is_some() || !self.settings.show_meter;
                self.leave_mini();
            }
            UiRequest::MiniPlayer => self.mini_toggle = true,
            UiRequest::UserGuide => self.open_guide(),
            UiRequest::Equalizer => {
                if self.eq_open {
                    self.eq_open = false;
                } else {
                    self.open_equalizer();
                }
            }
            UiRequest::ToggleMute => self.toggle_mute(),
            UiRequest::PlaylistRename | UiRequest::PlaylistExport | UiRequest::PlaylistDelete => {
                // The menu bar's way to what the playlist's right-click menu offers.
                let open = match self.nav {
                    Nav::Playlist(id) => self
                        .playlists
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| (id, p.name.clone())),
                    _ => None,
                };
                match (open, request) {
                    (None, _) => {
                        self.info_toast(self.s().notice_open_playlist_first);
                        self.leave_mini();
                    }
                    (Some((id, name)), UiRequest::PlaylistRename) => {
                        // The name is typed into the sidebar: as for Find, not behind a
                        // sheet, and not without the whole window.
                        if !self.sheet_open() {
                            self.renaming = Some((id, name, true));
                            self.leave_mini();
                        }
                    }
                    (Some((id, name)), UiRequest::PlaylistExport) => {
                        self.export_playlist(id, &name);
                    }
                    (Some((id, name)), _) => {
                        self.dialog = Some(Dialog::DeletePlaylist(id, name));
                    }
                }
            }
            UiRequest::SongPlay
            | UiRequest::SongPlayNext
            | UiRequest::SongPlaySimilar
            | UiRequest::SongAddToQueue
            | UiRequest::SongToggleFavorite
            | UiRequest::SongShowInFinder
            | UiRequest::SongInfo
            | UiRequest::SongCorrect => self.song_command(request),
        }
    }

    /// What was asked for is in the full window only: the mini player gives way to it
    /// (in the next pass, see `ui`).
    fn leave_mini(&mut self) {
        self.mini_toggle |= self.mini.is_some();
    }

    fn toggle_right_panel(&mut self, panel: RightPanel) {
        self.settings.right_panel =
            panel_after(self.settings.right_panel, panel, self.mini.is_some());
        self.leave_mini();
        if panel == RightPanel::Queue {
            self.queue_scroll_to_current = true;
            self.queue_scroll_forced = true;
        }
    }

    // ----- navigation -----------------------------------------------------------------

    /// Opens `nav` with `query` in its search field.
    fn show_search(&mut self, nav: Nav, query: &str) {
        self.go(nav.clone());
        self.views.entry(nav).or_default().query = query.to_string();
    }

    /// The song that plays went from `from` to `to` (the queue `step` places on): what
    /// shows `from` now, and so will move on with it.
    fn playback_move(&self, from: TrackId, to: TrackId, step: isize) -> PlaybackMove {
        let selections = self
            .views
            .iter()
            .map(|(nav, state)| (nav, &state.selection));
        PlaybackMove {
            in_menu: crate::platform::menu::is_tracking(),
            ..PlaybackMove::new(
                from,
                to,
                step,
                self.info_track,
                self.phone_shows_info_of(from),
                selections,
                self.phone_mode,
            )
        }
    }

    /// Moves what showed the song that played on to the one that plays now, once
    /// nothing acts on it any more. Called at the end of a pass, after its keys and
    /// clicks were handled; it waits while a menu is open (an egui one, or the menu bar
    /// of a Mac) and while a press on a control goes on (the stars of Song Info, of a
    /// phone's info sheet: let go, it rates the song it was pressed on, not the next
    /// one), and what the menus and shortcuts asked for is done first: all of that
    /// was asked of what was on screen, the song that played.
    fn settle_playback_move(&mut self, ctx: &egui::Context) {
        if self.playback_moved.is_none() {
            return;
        }
        if acted_on(ctx) {
            // (A menu that closes wakes nothing: it is looked at again shortly.)
            ctx.request_repaint_after(MENU_LOOK_AGAIN);
            return;
        }
        self.handle_requests();
        if let Some(moved) = self.playback_moved.take() {
            self.follow_playback(&moved);
            // What this pass drew is from before the move.
            ctx.request_repaint();
        }
    }

    /// The window shows nothing (closed, minimised, covered): no pass draws, and
    /// `settle_playback_move` does not come. What showed the song that played is moved
    /// on before what is asked for now is done (a command of the menu bar or its key:
    /// meant for the song that plays, as nothing else is shown), unless it was noted
    /// while a menu was open: what was chosen in that menu goes first.
    fn settle_unseen_playback_move(&mut self, ctx: &egui::Context) {
        let Some(moved) = &self.playback_moved else {
            return;
        };
        if crate::platform::menu::is_tracking() {
            ctx.request_repaint_after(MENU_LOOK_AGAIN);
            return;
        }
        if moved.in_menu {
            self.handle_requests();
        }
        if let Some(moved) = self.playback_moved.take() {
            self.follow_playback(&moved);
        }
    }

    /// The song a command of the Song menu means when no song is chosen: the one that
    /// played when what shows it was last moved on (a menu opened before the song
    /// changed was opened for it), else the one that plays.
    fn song_without_selection(&self) -> Option<TrackId> {
        self.playback_moved
            .as_ref()
            .map(|moved| moved.from)
            .or(self.player.current.map(|current| current.track_id))
    }

    /// The song that plays went from `moved.from` to `moved.to`: the next song, Next or
    /// Previous, a crossfade, a change of the queue. What showed `from` when it did
    /// moves on to `to`, so that the info (and the lyrics in it) follows the music
    /// instead of staying on a song that is over: the info asked for that song, the
    /// info sheet of a phone, and the one song selected in a list (see
    /// `follow_in_lists`). Several songs selected stay as they are, and so does a
    /// selection of another song, and what was chosen after the change.
    fn follow_playback(&mut self, moved: &PlaybackMove) {
        self.info_track = moved.info_after(self.info_track);
        if let Some(song) = moved.sheet {
            self.phone_follow_playback(song, moved.to);
        }
        self.follow_in_lists(moved);
    }

    /// The menus' and the Finder's requests that wait.
    fn handle_requests(&mut self) {
        let requests: Vec<UiRequest> = self
            .ui_requests
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for request in requests {
            self.handle_request(request);
        }
    }

    fn go(&mut self, nav: Nav) {
        if nav == self.nav {
            return;
        }
        self.key_pane = KeyPane::List;
        self.info_track = None;
        let detail = matches!(
            nav,
            Nav::Album(_) | Nav::Artist(_) | Nav::Genre(_) | Nav::Composer(_)
        );
        // A smart playlist that is gone (renamed, deleted) has nothing to show.
        if let Nav::Smart(name) = &nav
            && !self
                .settings
                .smart_playlists
                .iter()
                .any(|p| &p.name == name)
        {
            return;
        }
        if detail {
            self.history.push(self.nav.clone());
        } else {
            self.history.clear();
        }
        self.nav = nav;
    }

    /// The pages of an album that is another one now (`moved`: its key before, and now)
    /// are the pages of that one, where they are: the one that is open, and those that
    /// Back leads to. No page is opened by it: a scan in the background finds such
    /// albums, and the listener may be anywhere (on a phone in the player, or on
    /// another tab, where `nav` still says what was opened last).
    fn album_pages_follow(&mut self, moved: (u64, u64)) {
        album_pages_follow(&mut self.nav, &mut self.history, moved);
        self.phone.follow_album(moved);
        // What was searched for on the page, and what is selected there.
        if let Some(mut state) = self.views.remove(&Nav::Album(moved.0)) {
            state.built = None;
            self.views.insert(Nav::Album(moved.1), state);
        }
    }

    fn go_back(&mut self) {
        let back = back_from(
            &mut self.history,
            &self.settings.smart_playlists,
            &self.playlists,
        );
        if let Some(previous) = back {
            self.info_track = None;
            self.nav = previous;
        }
    }

    /// Shows the playing track in the song list. Nothing for a song that has no row
    /// there (one of a media server: see `player_bar::song_to_show`).
    fn go_to_current(&mut self) {
        let playing = self.player.current.map(|current| current.track_id);
        let Some(track) = player_bar::song_to_show(&self.snapshot, playing) else {
            return;
        };
        self.leave_mini();
        self.history.clear();
        self.info_track = None;
        self.nav = Nav::Songs;
        let state = self.views.entry(Nav::Songs).or_default();
        state.query.clear();
        state.built = None;
        state.selection = HashSet::from([track as u64]);
        state.anchor = Some(track as u64);
        state.cursor = Some(track as u64);
        self.key_pane = KeyPane::List;
        // The row index is resolved when the rows are rebuilt.
        state.scroll_to = Some(usize::MAX);
    }

    // ----- toasts ---------------------------------------------------------------------

    fn info_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            warning: false,
            action: None,
            expires: Some(Instant::now() + Duration::from_secs(6)),
        });
    }

    /// Says so where a folder that was just linked is read in this run only (an
    /// iPhone could not keep its link), with a button that tries again.
    fn tell_links_not_kept(&mut self) {
        if files::links_not_kept() == 0 {
            return;
        }
        let s = self.s();
        self.toast = Some(Toast {
            text: s.phone_link_not_kept.into(),
            warning: true,
            action: Some((s.phone_link_keep_again.into(), ToastAction::KeepLinks)),
            expires: None,
        });
    }

    /// Says that some of the music that was to be brought into the app's folder did
    /// not come, how many files did and which did not: it stays until it is put
    /// away. `again`: with a button that asks for the music again.
    fn tell_left_out(&mut self, told: &crate::storage::files::BroughtIn, again: bool) {
        let action = again.then(|| {
            let folder = self.import_was_folder;
            (
                self.s().phone_import_again.to_string(),
                ToastAction::ImportAgain { folder },
            )
        });
        self.toast = Some(Toast {
            text: self.lang.import_left_out(told.files, &told.left_out),
            warning: true,
            action,
            expires: None,
        });
    }

    /// Says that what was chosen, or handed over by another app, could not be read (on
    /// a phone, where it is copied before it comes here: a file that is not
    /// downloaded from a cloud drive yet, one the app was given no right to). By name
    /// where the names are known.
    fn tell_unread(&mut self) {
        let told = crate::storage::files::brought_in();
        if told.left_out.is_empty() {
            self.warn_toast(self.s().phone_file_unread);
        } else {
            self.tell_left_out(&told, false);
        }
    }

    /// The button of [`Self::tell_links_not_kept`].
    fn keep_links_again(&mut self) {
        if files::keep_links_again() {
            self.info_toast(self.s().phone_link_kept);
        } else {
            self.tell_links_not_kept();
        }
    }

    fn warn_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            warning: true,
            action: None,
            expires: Some(Instant::now() + Duration::from_secs(10)),
        });
    }

    fn show_notice(&mut self, notice: &Notice) {
        let s = self.s();
        match notice {
            Notice::TrackSkipped { track_id, kind } => {
                let title = self
                    .track(*track_id)
                    .map_or_else(|| "?".to_string(), |t| t.title.clone());
                let reason = match kind {
                    PlaybackErrorKind::FileMissing => s.skip_missing,
                    PlaybackErrorKind::FileUnreadable => s.skip_unreadable,
                    PlaybackErrorKind::Unsupported => s.skip_unsupported,
                    PlaybackErrorKind::Corrupt => s.skip_corrupt,
                };
                self.warn_toast(self.lang.skipped(&title, reason));
            }
            Notice::TooManyFailures => {
                self.alert = Some(Toast {
                    text: s.notice_too_many_failures.into(),
                    warning: true,
                    action: None,
                    expires: None,
                });
            }
            Notice::DeviceLost => {
                self.alert = Some(Toast {
                    text: s.notice_device_lost.into(),
                    warning: true,
                    action: Some((s.notice_device_lost_action.into(), ToastAction::RetryOutput)),
                    expires: None,
                });
            }
            Notice::OutputUnavailable(error) => {
                let selected_missing = matches!(error, crate::audio::OutputError::DeviceNotFound)
                    && self.settings.output_device.is_some();
                let (text, action) = if selected_missing {
                    (
                        s.notice_selected_device_missing,
                        (s.notice_open_settings, ToastAction::OpenPlaybackSettings),
                    )
                } else {
                    (
                        s.notice_no_output,
                        (s.notice_retry, ToastAction::RetryOutput),
                    )
                };
                self.alert = Some(Toast {
                    text: text.into(),
                    warning: true,
                    action: Some((action.0.into(), action.1)),
                    expires: None,
                });
            }
        }
    }

    fn library_error_toast(&mut self, error: &LibraryError) {
        let s = self.s();
        tracing::warn!("library operation failed: {error}");
        self.warn_toast(match error {
            LibraryError::AlreadyAdded => s.notice_folder_already_added,
            LibraryError::InsideExistingFolder(_) => s.notice_folder_inside_existing,
            LibraryError::ContainsExistingFolder(_) => s.notice_folder_contains_existing,
            LibraryError::NotADirectory => s.notice_not_a_folder,
            _ => s.notice_generic_error,
        });
    }

    // ----- files ----------------------------------------------------------------------

    /// Adds a music folder. The folder is looked at and written to the database on the
    /// edit thread (a drive that is slow to answer, a database that is busy): what came
    /// of it is told in a later frame.
    fn add_folder(&mut self, path: PathBuf) {
        self.edit(move |library| {
            Some(match library.add_folder(&path) {
                Ok(_) => {
                    // A Mac app in the sandbox kept the right to read the folder as
                    // it was chosen: now that the folder stays, that right stands for
                    // what lies in it too. (Not before: see below.)
                    #[cfg(target_os = "macos")]
                    files::folder_added(&path);
                    AppEvent::FolderAdded(path)
                }
                Err(error) => {
                    // On a phone (and for a Mac app in the sandbox) the folder was
                    // linked as it was chosen: a link that nothing uses is dropped
                    // (not the one of a folder that is in the library already). Only
                    // that link: a folder that holds one of the library's is not
                    // taken, and the right to read that one must stay.
                    if !matches!(error, crate::library::LibraryError::AlreadyAdded) {
                        files::forget_linked_folder(&path);
                    }
                    AppEvent::EditFailed(error)
                }
            })
        });
    }

    /// The library follows linked folders that were found at another place, as it does
    /// when the app starts (see `app::run`): one that cannot be followed is at least
    /// read at its new place. (On the edit thread: the drive was plugged in just now,
    /// and a scan may hold the database. The albums that are others by it are told by
    /// the library, see `sync_songs`.)
    fn follow_folders(&self, moved: Vec<(PathBuf, PathBuf)>) {
        self.edit(move |library| {
            follow_folders(library, &moved);
            None
        });
    }

    /// Shows a file dialog. What the user chooses arrives as [`AppEvent::Picked`] (at
    /// once where the dialog blocks, later on an iPhone); nothing arrives if they cancel.
    fn pick(&self, purpose: PickFor, request: PickRequest) {
        let (events, core) = (self.events_tx.clone(), self.core.clone());
        // Nobody is there to answer the system's dialog in a test.
        #[cfg(test)]
        if let Some(paths) = monkey::pick(&request) {
            let _ = events.send(AppEvent::Picked(purpose, paths));
            return;
        }
        files::pick(request, move |paths| {
            let _ = events.send(AppEvent::Picked(purpose, paths));
            core.request_repaint();
        });
    }

    /// What was chosen in a file dialog shown by [`Self::pick`].
    fn picked(&mut self, purpose: PickFor, mut paths: Vec<PathBuf>) {
        // (A picker that is put away answers nothing at all.)
        if crate::platform::PHONE && paths.is_empty() && purpose.tells_unread() {
            return self.tell_unread();
        }
        match purpose {
            // On a phone what was chosen has been copied into the app's own music
            // folder, which is in the library already: it only has to be read.
            PickFor::ImportMusic if crate::platform::PHONE => {
                // (What could not be copied: a file that is not downloaded from a
                // cloud drive yet, one the app was given no right to.)
                let told = crate::storage::files::brought_in();
                if paths.is_empty() && told.left_out.is_empty() {
                    self.warn_toast(self.s().phone_import_failed);
                } else if paths.is_empty() {
                    self.tell_left_out(&told, true);
                } else {
                    if !told.left_out.is_empty() {
                        self.import_left_out = Some(told);
                    }
                    self.announce_scan = true;
                    self.core.library.rescan();
                }
            }
            // The phone screens on a desk: music is used where it is.
            PickFor::ImportMusic => self.open_paths(paths),
            PickFor::MusicFolder => {
                // On a phone the folder was linked as it was chosen: nothing comes
                // back if the system did not let it be kept.
                if paths.is_empty() && crate::platform::PHONE {
                    self.warn_toast(self.s().phone_link_failed);
                }
                for folder in paths {
                    self.add_folder(folder);
                }
                self.tell_links_not_kept();
            }
            PickFor::Open => self.open_paths(paths),
            PickFor::Correction => {
                if let Some(file) = paths.pop() {
                    self.import_correction(&file);
                }
            }
            PickFor::Room => {
                if let Some(file) = paths.pop() {
                    self.import_room(&file);
                }
            }
            PickFor::Playlist => {
                if let Some(file) = paths.pop() {
                    self.import_playlist(file);
                }
            }
            PickFor::AppleLibrary => {
                if let Some(file) = paths.pop() {
                    self.import_apple_library(file);
                }
            }
            PickFor::ExportData => {
                if let Some(dest) = paths.pop() {
                    self.write_library_data(dest, true);
                }
            }
            PickFor::ImportData => {
                if let Some(file) = paths.pop() {
                    self.import_library_data(file);
                }
            }
            PickFor::ExportPlaylist(id) => {
                if let Some(dest) = paths.pop() {
                    self.write_playlist(id, dest);
                }
            }
            PickFor::SaveLog => {
                if let Some(dest) = paths.pop() {
                    self.write_log(dest);
                }
            }
        }
    }

    fn pick_folder(&mut self) {
        let request = PickRequest::new(PickKind::Folder).title(self.s().dialog_choose_folder);
        self.pick(PickFor::MusicFolder, request);
    }

    /// On a phone: asks for music files, or for a folder of music, to bring into the
    /// app's folder.
    fn import_music(&mut self, kind: PickKind) {
        self.import_was_folder = matches!(kind, PickKind::Folder);
        // (What an earlier bringing-in left untold is not this one's.)
        let _ = crate::storage::files::brought_in();
        self.pick(PickFor::ImportMusic, PickRequest::new(kind));
    }

    /// Puts the sample music that comes with the app into its music folder (an iPhone)
    /// and reads it.
    pub(super) fn add_sample_music(&mut self) {
        match crate::platform::files::add_sample_music(self.s().phone_sample_folder) {
            Ok(_) => {
                tracing::info!("sample music added");
                self.announce_scan = true;
                self.core.library.rescan();
            }
            Err(error) => {
                tracing::warn!("the sample music could not be added: {error}");
                self.warn_toast(self.s().phone_sample_failed);
            }
        }
    }

    /// On a phone: asks for a folder of music to use where it is (in iCloud Drive, on
    /// a drive that is plugged in), without a copy.
    fn link_folder(&mut self) {
        self.pick(
            PickFor::MusicFolder,
            PickRequest::new(PickKind::FolderInPlace),
        );
    }

    fn pick_files(&mut self) {
        let s = self.s();
        let request = PickRequest::new(PickKind::Files)
            .title(s.dialog_choose_files)
            .filter(s.dialog_filter_audio, AUDIO_EXTENSIONS)
            .filter(s.dialog_filter_playlist, PLAYLIST_EXTENSIONS);
        self.pick(PickFor::Open, request);
    }

    /// Asks for a correction file (Equalizer APO format) and imports it.
    fn pick_correction_file(&mut self) {
        let s = self.s();
        let request = PickRequest::new(PickKind::File)
            .title(s.correction_choose)
            .filter(s.correction_filter_text, &["txt"]);
        self.pick(PickFor::Correction, request);
    }

    /// Asks for the impulse response of a room correction and imports it.
    pub(super) fn pick_room_file(&mut self) {
        let s = self.s();
        let request = PickRequest::new(PickKind::File)
            .title(s.room_choose)
            .filter(s.room_filter_text, &["wav", "flac", "aiff", "aif", "wv"]);
        self.pick(PickFor::Room, request);
    }

    /// Reads a sound file as the impulse response of a room correction, keeps it in
    /// a file of the app's own and applies it. (Read here, on the window's thread:
    /// such a file is a second or two of sound.)
    pub(super) fn import_room(&mut self, file: &Path) {
        use crate::audio::room::{Impulse, Unusable};
        let s = self.s();
        let impulse = match Impulse::load(file) {
            Ok(impulse) => impulse,
            Err(Unusable::TooLong) => return self.warn_toast(s.room_err_long),
            Err(Unusable::Unreadable(_) | Unusable::Silent) => {
                return self.warn_toast(s.room_err_read);
            }
        };
        if let Err(error) = impulse.save(&self.core.paths.room_file()) {
            tracing::warn!("the room correction could not be kept: {error}");
            return self.warn_toast(s.room_err_keep);
        }
        self.settings.room = Some(app::settings::RoomSetting {
            name: impulse.name.clone(),
            enabled: true,
        });
        // (A new response is new to every device's settings: switched on for the
        // device the sound goes to, and for no other until it is switched on there.)
        for device in &mut self.settings.device_sounds {
            device.sound.room = false;
        }
        if let Some(shared) = self.settings.shared_sound.as_mut() {
            shared.room = false;
        }
        let impulse = Arc::new(impulse);
        self.room_response = Some(impulse.clone());
        self.core.player.send(Command::SetRoom(Some(impulse)));
    }

    /// The response of the room correction: read from its file the first time it is
    /// asked for. `None`, and the room correction taken off the settings with a
    /// word to the listener, when what was kept is gone or is no longer what was
    /// written.
    fn room_response(&mut self) -> Option<Arc<crate::audio::room::Impulse>> {
        if self.room_response.is_none() {
            self.room_response =
                crate::audio::room::Impulse::open(&self.core.paths.room_file()).map(Arc::new);
        }
        if self.room_response.is_none() && self.settings.room.take().is_some() {
            self.settings.keep_sound();
            self.warn_toast(self.s().room_lost);
        }
        self.room_response.clone()
    }

    /// The sound settings in force are those of the device the sound goes to (see
    /// `app::settings::SoundSettings`): when the player says it goes to another one,
    /// that device's are put in force here as the player has put them in force
    /// there. A phone has no device to tell from another.
    fn follow_sound_device(&mut self) {
        if crate::platform::PHONE || self.player.sound_device == self.sound_device {
            return;
        }
        let Some(device) = self.player.sound_device.clone() else {
            return;
        };
        let edit = self.peq_edit.as_ref();
        let heard = |now: &Settings| edit.is_none_or(|edit| now.edits_what_is_heard(edit));
        let before = heard(&self.settings);
        self.settings.follow_device(&device.id, &device.name);
        let after = heard(&self.settings);
        self.sound_device = Some(device);
        // (The editor stays open with the bands that were set, and goes on being for
        // the settings it was opened for.)
        if before && !after {
            self.info_toast(self.s().notice_correction_elsewhere);
        }
    }

    /// Gives the player the sound settings of all devices when they are not what it
    /// was last given: it applies those of a device before it plays through it. A
    /// correction that is being edited is among them (see `Settings::sounds`).
    fn send_sounds(&mut self) {
        if self.room_response.is_none() && self.settings.any_sound_with_room() {
            self.room_response();
        }
        let sounds = self
            .settings
            .sounds(self.room_response.as_ref(), self.peq_edit.as_ref());
        if sounds != self.sent_sounds {
            self.sent_sounds = sounds.clone();
            self.core.player.send(Command::SetSounds(Arc::new(sounds)));
        }
    }

    /// Whether the device the sound goes to has sound settings of its own.
    pub(super) fn device_has_own_sound(&self) -> bool {
        self.sound_device
            .as_ref()
            .is_some_and(|device| self.settings.has_own_sound(&device.id))
    }

    /// Gives the device the sound goes to sound settings of its own (a copy of those
    /// in force), or takes them away again: then it plays with the shared ones.
    pub(super) fn set_device_own_sound(&mut self, own: bool) {
        let Some(device) = self.sound_device.clone() else {
            return;
        };
        match own {
            true => {
                if !self.settings.give_own_sound(&device.id, &device.name) {
                    let text = self
                        .lang
                        .device_sound_full(app::settings::MAX_DEVICE_SOUNDS);
                    self.warn_toast(&text);
                }
            }
            false => {
                self.settings.drop_own_sound(&device.id);
            }
        }
        self.send_sounds();
    }

    /// Takes the sound settings of a device away that the sound does not go to now.
    pub(super) fn forget_device_sound(&mut self, device: &str) {
        self.settings.drop_own_sound(device);
        self.send_sounds();
    }

    /// Switches the room correction that was imported on or off.
    pub(super) fn set_room_enabled(&mut self, on: bool) {
        let Some(room) = self.settings.room.as_mut() else {
            return;
        };
        room.enabled = on;
        let impulse = on.then(|| self.room_response()).flatten();
        if on && impulse.is_none() {
            // What was kept is gone or is no longer what was written: nothing to
            // apply (and the listener was told).
            return;
        }
        self.core.player.send(Command::SetRoom(impulse));
    }

    /// Virtual speakers for headphones on or off.
    pub(super) fn set_spatial(&mut self, on: bool) {
        if self.settings.spatial != on {
            self.settings.spatial = on;
            self.core.player.send(Command::SetSpatial(on));
        }
    }

    /// Takes the room correction away, with the file it is kept in.
    pub(super) fn remove_room(&mut self) {
        if self.settings.room.take().is_some() {
            let _ = std::fs::remove_file(self.core.paths.room_file());
            self.room_response = None;
            // (No device's settings have a room correction that is not there.)
            self.settings.keep_sound();
            self.core.player.send(Command::SetRoom(None));
        }
    }

    /// Reads a correction file, keeps it as a profile named after the file and applies
    /// it. A file that is not understood in full is not imported at all.
    fn import_correction(&mut self, file: &Path) {
        use crate::audio::{PeqError, PeqProfile, peq};
        use std::io::Read;

        let s = self.s();
        // AutoEq names its files "<headphone> ParametricEQ.txt".
        let stem = file.file_stem().map(|n| n.to_string_lossy().into_owned());
        let name = stem
            .as_deref()
            .map(|n| n.trim_end_matches("ParametricEQ").trim())
            .filter(|n| !n.is_empty())
            .unwrap_or(s.correction)
            .to_string();
        // Opened once and read with a limit: the file is whatever the user picked.
        let mut bytes = Vec::new();
        let read = std::fs::File::open(file).and_then(|f| {
            if !f.metadata()?.is_file() {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            f.take(peq::MAX_FILE_BYTES + 1).read_to_end(&mut bytes)
        });
        if read.is_err() || bytes.len() as u64 > peq::MAX_FILE_BYTES {
            self.warn_toast(s.correction_err_read);
            return;
        }
        let text = String::from_utf8_lossy(&bytes);
        let profile = match PeqProfile::parse(&name, &text) {
            Ok(profile) if !profile.name.is_empty() => profile,
            Ok(_) | Err(PeqError::Empty) => return self.warn_toast(s.correction_err_empty),
            Err(PeqError::TooManyFilters) => return self.warn_toast(s.correction_err_many),
            Err(PeqError::UnsupportedFilter(kind)) => {
                return self.warn_toast(self.lang.correction_unsupported(&kind));
            }
            Err(PeqError::UnsupportedCommand(command)) => {
                return self.warn_toast(self.lang.correction_unsupported_command(&command));
            }
            Err(PeqError::Malformed(line)) => {
                return self.warn_toast(self.lang.correction_malformed(&line));
            }
        };
        // Imported again under the same name: the new values replace the old.
        // (One more than are kept is not imported: no other is dropped for it.)
        if !keep_correction(&mut self.settings.corrections, profile.clone(), None) {
            return self.warn_toast(s.correction_full);
        }
        self.settings.correction = Some(profile.name.clone());
        self.info_toast(self.lang.correction_imported(&profile.name));
        self.send_sounds();
    }

    fn pick_playlist_to_import(&mut self) {
        let request = PickRequest::new(PickKind::File)
            .filter(self.s().dialog_filter_playlist, PLAYLIST_EXTENSIONS);
        self.pick(PickFor::Playlist, request);
    }

    /// Imports an M3U/M3U8 file as a playlist. Entries not yet in the library have their
    /// tags read, which can take a while on a slow drive, so this runs off the UI thread;
    /// the result arrives as an [`AppEvent`].
    fn import_playlist(&mut self, file: PathBuf) {
        let library = self.core.library.clone();
        let tx = self.events_tx.clone();
        let core = self.core.clone();
        let spawned = std::thread::Builder::new()
            .name("oneum-import".into())
            .spawn(move || {
                let _ = tx.send(AppEvent::PlaylistImported(library.import_m3u8(&file)));
                core.request_repaint();
            });
        if spawned.is_err() {
            self.warn_toast(self.s().notice_import_failed);
        }
    }

    /// Asks for an Apple Music library export.
    fn pick_apple_library(&mut self) {
        let request =
            PickRequest::new(PickKind::File).filter(self.s().dialog_filter_apple, &["xml"]);
        self.pick(PickFor::AppleLibrary, request);
    }

    /// Takes over an Apple Music library export, off the UI thread.
    fn import_apple_library(&mut self, file: PathBuf) {
        // The export names files where they are on the Mac it was made on. On a phone
        // the music is a copy of them: songs are found by the end of their path there.
        let elsewhere = self.phone_mode;
        let library = self.core.library.clone();
        let tx = self.events_tx.clone();
        let core = self.core.clone();
        let spawned = std::thread::Builder::new()
            .name("oneum-apple-import".into())
            .spawn(move || {
                let _ = tx.send(AppEvent::AppleImported(
                    library.import_apple_music_from(&file, elsewhere),
                ));
                core.request_repaint();
            });
        if spawned.is_err() {
            self.warn_toast(self.s().notice_apple_import_failed);
        }
    }

    /// The marked section of the current song in words, for the player bar and the
    /// phone's player: where it begins while only that is marked, and both ends once
    /// it is repeated.
    pub(super) fn section_words(&self) -> Option<String> {
        let section = self.player.section?;
        let from = crate::i18n::format_time(section.from_ms);
        Some(match section.to_ms {
            Some(to) => self
                .lang
                .section_repeating(&from, &crate::i18n::format_time(to)),
            None => self.lang.section_begun(&from),
        })
    }

    /// Begins making a correction profile on screen: from the profile that is selected
    /// (`from_selected`; one of the user's own is changed in place, one that comes with
    /// the app is the pattern of a new one), or from nothing but one flat band.
    pub(super) fn peq_edit_begin(&mut self, from_selected: bool) {
        use crate::audio::{PeqFilter, PeqKind, PeqProfile};
        let s = self.s();
        let own = self.settings.correction_is_imported();
        let pattern = self
            .settings
            .active_correction()
            .filter(|_| from_selected)
            .cloned();
        let (original, profile) = match pattern {
            Some(profile) if own => (Some(profile.name.clone()), profile),
            Some(profile) => {
                let name = format!("{} ({})", profile.name, s.correction_copy_mark);
                (None, PeqProfile { name, ..profile })
            }
            None => (
                None,
                PeqProfile {
                    name: s.correction_new_name.to_string(),
                    preamp_db: 0.0,
                    filters: vec![PeqFilter {
                        kind: PeqKind::Peak,
                        hz: 1_000.0,
                        gain_db: 0.0,
                        q: 1.0,
                    }],
                },
            ),
        };
        // A profile that could not be kept is not begun: that is said now, not after
        // its bands were set (while one is edited, none can be deleted to make room).
        if !correction_fits(
            &self.settings.corrections,
            &profile.name,
            original.as_deref(),
        ) {
            return self.warn_toast(s.correction_full);
        }
        let device = self.sound_device.as_ref().map(|device| device.id.as_str());
        self.peq_edit = Some(self.settings.begin_correction(original, profile, device));
        self.peq_edit_listen();
    }

    /// What is being edited is what is heard: sent to the player when it changed.
    pub(super) fn peq_edit_listen(&mut self) {
        self.send_sounds();
    }

    /// Keeps the profile that was edited among the user's own, and selects it in the
    /// settings it was made for (see [`Settings::correction_was_saved`]). One
    /// that was changed is replaced, and so is another of the name it is saved under
    /// (as a profile that is imported again replaces the one of its name). One more
    /// than are kept is not saved: the editor stays as it is, and the listener is told.
    pub(super) fn peq_edit_save(&mut self) {
        let Some(edit) = self.peq_edit.take() else {
            return;
        };
        let mut profile = edit.profile.clone().sanitized();
        if profile.name.is_empty() {
            profile.name = self.s().correction_new_name.to_string();
        }
        let kept = keep_correction(
            &mut self.settings.corrections,
            profile.clone(),
            edit.original.as_deref(),
        );
        if !kept {
            // (Its bands are in no file: they stay in the editor, to be saved under
            // the name of a profile that is there, or given up by the listener.)
            self.peq_edit = Some(edit);
            self.warn_toast(self.s().correction_full);
            return;
        }
        self.settings.correction_was_saved(&edit, &profile.name);
        self.info_toast(self.lang.correction_saved(&profile.name));
        self.send_sounds();
    }

    /// Deletes a correction profile of the listener's own. Was it the one applied (on
    /// whichever device), nothing is applied there afterwards (a built-in profile of
    /// the same name stays available).
    pub(super) fn delete_correction(&mut self, name: &str) {
        self.settings.corrections.retain(|p| p.name != name);
        self.settings.replace_correction(name, None);
        self.send_sounds();
    }

    /// Closes Settings as Escape or a click beside the sheet do. Not while a
    /// correction is being made on screen: closing ends that edit without keeping
    /// it, and a stray key or click must not cost the bands that were set (the
    /// editor has its own Save and Cancel).
    pub(super) fn close_settings_unless_editing(&mut self) {
        if self.settings_may_close() {
            self.settings_open = false;
        }
    }

    /// Whether Settings may go away now. Not while a correction is edited in it:
    /// what was not saved of it would be dropped without a word (every way of
    /// closing Settings asks this, a shortcut to another sheet as much as Escape).
    /// The pages of a phone ask the same of the page the editor is on: see
    /// `Phone::go_back`.
    pub(super) fn settings_may_close(&mut self) -> bool {
        if self.settings_open && self.peq_edit.is_some() {
            self.info_toast(self.s().notice_correction_editing);
            return false;
        }
        true
    }

    /// Gives up what was edited: what is selected is heard again.
    pub(super) fn peq_edit_cancel(&mut self) {
        self.peq_edit = None;
        self.send_sounds();
    }

    /// Switches between the full window and the mini player: the window made as small
    /// as the player bar, which is all it shows then, and kept above other windows.
    fn toggle_mini(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as Tell;
        // A window that fills the screen (on a Mac: a space of its own) is not one to
        // make as small as the player bar and keep above the others: what the window
        // system makes of a new size for such a window is nothing to count on (at
        // best the player bar alone, across the whole screen). The mini player is
        // asked for again once the window is a window. (While the window goes into
        // full screen or out of it, the window system says "full screen" all the
        // way: not then either.)
        if self.mini.is_none() && ctx.input(|i| i.viewport().fullscreen) == Some(true) {
            self.info_toast(self.s().notice_mini_full_screen);
            return;
        }
        if self.mini.is_none() && !self.settings_may_close() {
            return;
        }
        match self.mini.take() {
            None => {
                let full = ctx
                    .input(|i| i.viewport().inner_rect)
                    .map_or(egui::vec2(1180.0, 760.0), |rect| rect.size());
                self.mini = Some(full);
                // What only the full window shows is put away.
                self.settings_open = false;
                self.eq_open = false;
                self.guide_open = false;
                self.dialog = None;
                self.dialog_shown = false;
                self.folder_form = None;
                self.smart_editor = None;
                // (The window that links missing songs is a form like those: left
                // open unseen, it kept Space and Escape from the player.)
                self.relink = None;
                // (A playlist's name that is being typed is given up, as when anything
                // else is clicked: its field would come back without the keyboard.)
                self.renaming = None;
                // The search field is not there to have the keyboard: Escape does
                // not empty the search of a list that is not shown, and a "Find"
                // that has not reached the field yet does not wait for the whole
                // window to come back, whenever that is.
                self.search_had_focus = false;
                self.focus_search = false;
                let size = egui::vec2(MINI_WIDTH, theme::PLAYER_BAR_HEIGHT);
                ctx.send_viewport_cmd(Tell::MinInnerSize(size));
                ctx.send_viewport_cmd(Tell::InnerSize(size));
                ctx.send_viewport_cmd(Tell::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            }
            Some(full) => {
                ctx.send_viewport_cmd(Tell::WindowLevel(egui::WindowLevel::Normal));
                let least = egui::Vec2::from(LEAST_WINDOW);
                ctx.send_viewport_cmd(Tell::MinInnerSize(least));
                ctx.send_viewport_cmd(Tell::InnerSize(full.max(least)));
            }
        }
    }

    /// Everything on the window is larger with a zoom (⌘ +) and needs more room: the
    /// window cannot be made smaller than that, and grows where it is. (Left at its
    /// size, its buttons lay on one another and ended beyond its edge.)
    fn window_follows_zoom(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as Tell;
        // (A window in the middle of the screen is put there by the size it had in the
        // pass before: on another screen it is in its place only with the next one.)
        let screen = ctx.viewport_rect();
        if std::mem::replace(&mut self.screen_seen, screen) != screen {
            ctx.request_repaint();
        }
        let zoom = ctx.zoom_factor();
        if self.phone_mode {
            // A screen does not grow: it is not zoomed in further than its pages can
            // be laid out (with the keys of a keyboard, the one way to zoom there).
            let widest = screen.width() * zoom / NARROWEST_PHONE;
            if zoom > widest.max(1.0) {
                ctx.set_zoom_factor(widest.max(1.0));
            }
            return;
        }
        if self.zoom_fitted == zoom {
            return;
        }
        // (What the window reports is in points of the zoom of the pass before.)
        if self.zoom_seen != zoom {
            self.zoom_seen = zoom;
            ctx.request_repaint();
            return;
        }
        let before = std::mem::replace(&mut self.zoom_fitted, zoom);
        let (size, screen, fills_it) = ctx.input(|i| {
            let window = i.viewport();
            (
                window.inner_rect.map(|rect| rect.size()),
                window.monitor_size,
                window.fullscreen == Some(true) || window.maximized == Some(true),
            )
        });
        let least = match &mut self.mini {
            Some(full) => {
                *full *= before / zoom;
                egui::vec2(MINI_WIDTH, theme::PLAYER_BAR_HEIGHT)
            }
            None => LEAST_WINDOW.into(),
        };
        let least = screen.map_or(least, |screen| least.min(screen));
        ctx.send_viewport_cmd(Tell::MinInnerSize(least));
        let Some(size) = size.filter(|_| !fills_it) else {
            return;
        };
        let wanted = match self.mini {
            Some(_) => least,
            None => size.max(least),
        };
        if wanted != size {
            ctx.send_viewport_cmd(Tell::InnerSize(wanted));
        }
    }

    /// What a rating is called in a menu ("3 Stars"; "No Rating" for 0).
    pub(super) fn rating_words(&self, stars: u8) -> &'static str {
        let s = self.s();
        match stars {
            0 => s.rating_none,
            1 => s.rating_1,
            2 => s.rating_2,
            3 => s.rating_3,
            4 => s.rating_4,
            _ => s.rating_5,
        }
    }

    /// What the next step of marking a section does, as a menu says it.
    pub(super) fn section_step(&self) -> &'static str {
        match self.player.section {
            None => self.s().section_mark_start,
            Some(section) if section.to_ms.is_none() => self.s().section_mark_end,
            Some(_) => self.s().section_off,
        }
    }

    /// Asks where the library's own data is to be written (see `library::backup`).
    pub(super) fn pick_data_export(&mut self) {
        let request = PickRequest::new(PickKind::SaveAs(self.s().data_file_name.into()))
            .filter(self.s().dialog_filter_data, &["json"]);
        self.pick(PickFor::ExportData, request);
    }

    /// Asks for a file of library data to take in.
    pub(super) fn pick_data_import(&mut self) {
        let request =
            PickRequest::new(PickKind::File).filter(self.s().dialog_filter_data, &["json"]);
        self.pick(PickFor::ImportData, request);
    }

    /// What tells the window something from another thread: the event is sent and the
    /// window looks again.
    fn teller(&self) -> impl Fn(AppEvent) + Send + 'static {
        let (events, core) = (self.events_tx.clone(), self.core.clone());
        move |event| {
            let _ = events.send(event);
            core.request_repaint();
        }
    }

    /// The saved searches the settings keep, as library data holds them.
    fn searches_to_write(&self) -> Vec<crate::library::backup::Search> {
        (self.settings.smart_playlists.iter())
            .map(|search| crate::library::backup::Search {
                name: search.name.clone(),
                query: search.query.clone(),
            })
            .collect()
    }

    /// Writes the library's own data to `dest`, with the saved searches the settings
    /// keep. On the edit thread: the destination may be slow to answer. With `hand_out`
    /// the written file is offered to the user where the system has them choose its
    /// place afterwards (a phone): it is done once it is there, not when it is written
    /// (and nothing is said if the question was put away). A verification run reads it
    /// where it was written.
    fn write_library_data(&mut self, dest: PathBuf, hand_out: bool) {
        let searches = self.searches_to_write();
        let tell = self.teller();
        self.edit(move |library| {
            let written = library
                .export_data(&dest, &searches)
                .inspect_err(|error| tracing::warn!("library data export failed: {error}"))
                .ok();
            match written {
                Some(written) if hand_out => {
                    files::hand_out(&dest, move |outcome| match outcome {
                        HandedOut::Kept => tell(AppEvent::DataExported(Some(written))),
                        HandedOut::PutAway => {}
                        HandedOut::Failed => tell(AppEvent::DataExported(None)),
                    });
                    None
                }
                written => Some(AppEvent::DataExported(written)),
            }
        });
    }

    /// Takes in library data from `file`, on the edit thread.
    fn import_library_data(&mut self, file: PathBuf) {
        self.edit(move |library| Some(AppEvent::DataImported(library.import_data(&file))));
    }

    /// The saved searches that came with library data join those of the settings (see
    /// `Settings::take_in_searches`). Returns how many were taken in.
    fn take_in_searches(&mut self, searches: &[crate::library::backup::Search]) -> usize {
        self.settings.take_in_searches(
            searches
                .iter()
                .map(|search| (search.name.as_str(), search.query.as_str())),
        )
    }

    fn export_playlist(&mut self, id: i64, name: &str) {
        let request = PickRequest::new(PickKind::SaveAs(format!("{name}.m3u8")))
            .filter(self.s().dialog_filter_playlist, &["m3u8"]);
        self.pick(PickFor::ExportPlaylist(id), request);
    }

    /// What earlier runs left of their errors, a few lines at most: how the system says
    /// they ended when that was not the listener's doing (Android: `exits.txt`, see
    /// `MainActivity.recordLastExits`), the app's own last panics from its log, and the
    /// last exception of the Java side. Shown on the About page of a phone, where
    /// nobody can look into the app's folders: it is what to pass on with a report.
    pub(super) fn past_errors(&mut self) -> &[String] {
        let log_dir = self.core.paths.log_dir.clone();
        self.past_errors.get_or_insert_with(|| {
            let short = |line: &str| line.chars().take(400).collect::<String>();
            let mut lines = Vec::new();
            if let Ok(text) = std::fs::read_to_string(log_dir.join("exits.txt")) {
                lines.extend(bad_exits(&text).into_iter().map(short));
            }
            if let Ok(bytes) = std::fs::read(log_dir.join("oneum.log")) {
                let text = String::from_utf8_lossy(&bytes);
                // What the app said of itself: a panic, or the graphics device failing.
                let said: Vec<&str> = text
                    .lines()
                    .filter(|l| l.contains("panic:") || l.contains(" ERROR graphics:"))
                    .collect();
                lines.extend(said.iter().rev().take(4).rev().map(|line| short(line)));
                lines.extend(memory_of_earlier_runs(&text).into_iter().map(short));
            }
            if let Ok(text) = std::fs::read_to_string(log_dir.join("crash-java.txt")) {
                // Of the last record: when, and what was thrown (not where from).
                let heads: Vec<&str> = text
                    .lines()
                    .filter(|l| !l.starts_with('\t') && !l.trim().is_empty())
                    .collect();
                lines.extend(heads.iter().rev().take(2).rev().map(|line| short(line)));
            }
            lines
        })
    }

    /// Puts `text` on the clipboard and says so.
    pub(super) fn copy_text(&mut self, ctx: &egui::Context, text: String) {
        if !crate::platform::copy_to_clipboard(&text) {
            ctx.copy_text(text);
        }
        self.info_toast(self.s().copied);
    }

    /// What is passed on when something went wrong, as one text for the clipboard:
    /// which app and what it draws with, how earlier runs ended (with what the system
    /// kept of a crash), what the log says of warnings, errors, the graphics and the
    /// memory, what the Java side wrote down, and the memory as it is now. More than
    /// the About page shows: a screen has room for a few lines, the clipboard for all.
    pub(super) fn error_report(&self) -> String {
        let log_dir = &self.core.paths.log_dir;
        // (Without the paths lines of earlier builds may hold: the text is passed on.)
        let read = |name: &str| {
            std::fs::read(log_dir.join(name))
                .map(|bytes| app::logging::without_paths(&String::from_utf8_lossy(&bytes)))
                .unwrap_or_default()
        };
        let mut about = vec![format!(
            "OnEum {} ({}), built {}",
            app::VERSION,
            std::env::consts::OS,
            app::BUILT
        )];
        if let Some(adapter) = renderer::adapter() {
            about.push(format!("drawn with: {adapter}"));
        }
        if let Some(note) = app::relaunch::read(&self.core.paths.data_dir) {
            about.push(format!(
                "last start anew after a lost device: at {} (seconds since 1970)",
                note.at
            ));
        }
        // The thread that watches has the list of mappings; here only what is cheap.
        let memory = memory::latest().unwrap_or_else(memory::read);
        report_text(
            &about,
            &read("exits.txt"),
            &read("oneum.log"),
            &read("crash-java.txt"),
            &memory.to_string(),
        )
    }

    /// On a phone, where the app's folders cannot be looked into: asks where to keep a
    /// copy of the log.
    pub(super) fn save_log(&mut self) {
        let request = PickRequest::new(PickKind::SaveAs("OnEum-log.txt".into()));
        self.pick(PickFor::SaveLog, request);
    }

    /// Copies the log to the file the user is to keep.
    fn write_log(&mut self, dest: PathBuf) {
        let log = self.core.paths.log_dir.join("oneum.log");
        let tell = self.teller();
        // Off the UI thread, after the edits before it: the place may be slow to answer.
        self.edit(move |_| {
            let copied = std::fs::read(&log).and_then(|mut text| {
                // Android: how earlier runs ended as the system tells it, and what the
                // Java side wrote down of a crash of its own (see `MainActivity`), go
                // with it.
                for (name, title) in [
                    ("exits.txt", "how earlier runs ended"),
                    ("crash-java.txt", "crashes of the Java side"),
                ] {
                    if let Ok(more) = std::fs::read(log.with_file_name(name)) {
                        text.extend_from_slice(format!("\n--- {title} ---\n").as_bytes());
                        text.extend_from_slice(&more);
                    }
                }
                // What is handed out holds no paths (see `logging::without_paths`).
                let text = app::logging::without_paths(&String::from_utf8_lossy(&text));
                std::fs::write(&dest, text)
            });
            match copied {
                Ok(()) => {
                    files::hand_out(&dest, move |outcome| {
                        if outcome == HandedOut::Failed {
                            tell(AppEvent::LogNotSaved);
                        }
                    });
                    None
                }
                Err(error) => {
                    tracing::warn!("the log could not be copied: {error}");
                    Some(AppEvent::LogNotSaved)
                }
            }
        });
    }

    /// Shows `path` in the file manager. A phone's shows folders of shared storage
    /// only (the one a song is in): the user is told when it cannot show this one.
    pub(super) fn reveal_path(&mut self, path: &Path) {
        if !finder::reveal(path) && crate::platform::PHONE_FILE_MANAGER {
            self.warn_toast(self.s().notice_cannot_show_folder);
        }
    }

    /// Writes a playlist to the file the user chose for it.
    fn write_playlist(&mut self, id: i64, dest: PathBuf) {
        let tell = self.teller();
        // Written on the edit thread: the destination may be slow to answer. On a phone
        // it is offered afterwards, and done once it is where the user chose.
        self.edit(move |library| {
            let written = library
                .export_m3u8(id, &dest)
                .inspect_err(|error| tracing::warn!("playlist export failed: {error}"))
                .ok();
            match written {
                Some(count) => {
                    files::hand_out(&dest, move |outcome| match outcome {
                        HandedOut::Kept => tell(AppEvent::PlaylistExported(Some(count))),
                        HandedOut::PutAway => {}
                        HandedOut::Failed => tell(AppEvent::PlaylistExported(None)),
                    });
                    None
                }
                None => Some(AppEvent::PlaylistExported(None)),
            }
        });
    }

    /// Handles paths from Finder, the Dock, drag-and-drop or the open panel: folders
    /// become music folders, playlists are imported, audio files are played.
    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        // On a phone what another app handed over was copied into the app's folder
        // before it came here: what of it did not come is told.
        if crate::platform::PHONE {
            let told = crate::storage::files::brought_in();
            if !told.left_out.is_empty() {
                self.tell_left_out(&told, false);
            }
        }
        // A Mac app in the sandbox may read what it was handed until it quits: the
        // right is kept for later runs while it is there.
        #[cfg(target_os = "macos")]
        {
            files::keep_access(&paths);
            self.tell_links_not_kept();
            if files::files_let_go() > 0 {
                self.warn_toast(self.s().notice_files_let_go);
            }
        }
        let mut files = Vec::new();
        for path in paths {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if path.is_dir() {
                self.add_folder(path);
            } else if PLAYLIST_EXTENSIONS.contains(&ext.as_str()) {
                self.import_playlist(path);
            } else {
                files.push(path);
            }
        }
        if files.is_empty() {
            return;
        }
        // Reading tags touches the disk: do it off the UI thread.
        let library = self.core.library.clone();
        let tx = self.events_tx.clone();
        let core = self.core.clone();
        let spawned = std::thread::Builder::new()
            .name("oneum-open".into())
            .spawn(move || {
                let each = library.import_paths(&files);
                // A copy the app made of a file (Android: one it could not read in
                // place) that turns out to be no music is not kept. (One that is, and
                // could not be stored, is tried again at the next start.)
                if let Some(copies) = crate::app::paths::AppPaths::imported_copies_dir() {
                    let unused = library.not_music(&files, &each);
                    crate::app::delete_own_copies(&copies, &unused);
                }
                let ids = each.into_iter().flatten().collect();
                let _ = tx.send(AppEvent::FilesImported(ids));
                core.request_repaint();
            });
        if spawned.is_err() {
            self.warn_toast(self.s().notice_generic_error);
        }
    }

    // ----- actions --------------------------------------------------------------------

    fn apply(&mut self, action: Action) {
        // A media server's track is not in the library: what belongs to the library
        // (favourites, playlists, removal) is not done to it.
        let local = |tracks: Vec<TrackId>| -> Vec<TrackId> {
            tracks
                .into_iter()
                .filter(|id| !Library::is_remote(*id))
                .collect()
        };
        let had_remote = |tracks: &[TrackId]| tracks.iter().any(|id| Library::is_remote(*id));
        let action = match action {
            Action::AddToPlaylist(_, ref tracks)
            | Action::NewPlaylistWith(ref tracks)
            | Action::SetFavorite(ref tracks, _)
            | Action::SetRating(ref tracks, _)
            | Action::RemoveFromLibrary(ref tracks)
                if had_remote(tracks) =>
            {
                let action = match action {
                    Action::AddToPlaylist(id, tracks) => Action::AddToPlaylist(id, local(tracks)),
                    Action::NewPlaylistWith(tracks) => Action::NewPlaylistWith(local(tracks)),
                    Action::SetFavorite(tracks, on) => Action::SetFavorite(local(tracks), on),
                    Action::SetRating(tracks, stars) => Action::SetRating(local(tracks), stars),
                    Action::RemoveFromLibrary(tracks) => Action::RemoveFromLibrary(local(tracks)),
                    other => other,
                };
                let empty = match &action {
                    Action::AddToPlaylist(_, tracks)
                    | Action::NewPlaylistWith(tracks)
                    | Action::SetFavorite(tracks, _)
                    | Action::SetRating(tracks, _)
                    | Action::RemoveFromLibrary(tracks) => tracks.is_empty(),
                    _ => false,
                };
                if empty {
                    self.info_toast(self.s().notice_not_for_network);
                    return;
                }
                action
            }
            other => other,
        };
        match action {
            // "Play" on nothing (an empty playlist) must not stop what is playing.
            Action::PlayTracks(tracks, _) if tracks.is_empty() => {}
            Action::PlayTracks(tracks, start_index) => {
                self.plays_asked += 1;
                self.core.player.send(Command::PlayTracks {
                    tracks,
                    start_index,
                });
            }
            Action::PlaySimilar(song) => self.play_similar(song),
            Action::PlayNext(tracks) => self.core.player.send(Command::PlayNext(tracks)),
            Action::Enqueue(tracks) => self.core.player.send(Command::Enqueue(tracks)),
            // Library edits wait for the database (a scan holding it, another program
            // locking the file): on the edit thread, never in a frame.
            Action::AddToPlaylist(id, tracks) => self.edit(move |library| {
                Some(match library.add_to_playlist(id, &tracks) {
                    Ok(()) => AppEvent::AddedToPlaylist {
                        id,
                        count: tracks.len(),
                    },
                    Err(error) => AppEvent::EditFailed(error),
                })
            }),
            Action::NewPlaylistWith(tracks) => {
                self.dialog = Some(Dialog::new_playlist(self.s().untitled_playlist, tracks));
            }
            Action::SetFavorite(tracks, favorite) => self.edit(move |library| {
                library
                    .set_favorite(&tracks, favorite)
                    .err()
                    .map(AppEvent::EditFailed)
            }),
            Action::SetRating(tracks, stars) => self.edit(move |library| {
                library
                    .set_rating(&tracks, stars)
                    .err()
                    .map(AppEvent::EditFailed)
            }),
            Action::Reveal(id) => {
                if let Some(track) = self.snapshot.get(id).cloned() {
                    if crate::library::cue::sheet_of(&track.path).is_some() {
                        // Its audio file is found by reading the sheet: not in a frame.
                        let (tx, core, sheet_track) =
                            (self.events_tx.clone(), self.core.clone(), track.clone());
                        let spawned = std::thread::Builder::new()
                            .name("oneum-reveal".into())
                            .spawn(move || {
                                let file = sheet_track.audio_file().into_owned();
                                let _ = tx.send(AppEvent::Reveal(file));
                                core.request_repaint();
                            });
                        if spawned.is_err() {
                            // The sheet, then: it is beside its audio file.
                            self.reveal_path(track.file());
                        }
                    } else {
                        self.reveal_path(&track.path);
                    }
                }
            }
            Action::ShowInfo(id) => {
                self.info_track = Some(id);
                self.settings.right_panel = RightPanel::Info;
                // Asked for now: it is not moved on with a song that changed before.
                if let Some(moved) = self.playback_moved.as_mut() {
                    moved.chose_info();
                }
            }
            Action::RemoveFromPlaylist(id, items) => {
                self.edit(move |library| remove_from_playlist(library, id, &items))
            }
            Action::MovePlaylistItems(id, items, to_index) => self.edit(move |library| {
                library
                    .move_playlist_items(id, &items, to_index)
                    .err()
                    .map(AppEvent::EditFailed)
            }),
            Action::RemoveFromLibrary(tracks) => {
                // Told once, when the dialog comes up: whether copies of the app's own
                // go with these songs (Android: music it could not read where it was).
                // (Or music of a network folder that is kept on the device.)
                let copies = crate::app::paths::AppPaths::imported_copies_dir();
                let kept = self.keeping.keeper().root();
                let own_copies =
                    tracks
                        .iter()
                        .filter_map(|&id| self.snapshot.get(id))
                        .any(|track| {
                            track.path.starts_with(kept)
                                || (copies.is_some() && track.path.parent() == copies.as_deref())
                        });
                self.dialog = Some(Dialog::RemoveTracks { tracks, own_copies });
            }
            Action::Go(nav) => self.go(nav),
            Action::ToggleColumn(kind) => {
                let columns = &mut self.settings.list_columns;
                let flag = match kind {
                    ColumnKind::Format => &mut self.settings.show_format_column,
                    ColumnKind::Year => &mut columns.year,
                    ColumnKind::Genre => &mut columns.genre,
                    ColumnKind::Plays => &mut columns.plays,
                    ColumnKind::Rating => &mut columns.rating,
                    ColumnKind::Added => &mut columns.added,
                    ColumnKind::LastPlayed => &mut columns.last_played,
                };
                *flag = !*flag;
            }
            Action::RenameSmart(name) => {
                if let Some(smart) = self
                    .settings
                    .smart_playlists
                    .iter()
                    .find(|p| p.name == name)
                {
                    self.dialog = Some(Dialog::smart_playlist(
                        &smart.name,
                        smart.query.clone(),
                        Some(name),
                    ));
                }
            }
            Action::TogglePin(pin) => {
                // Albums by the key they are shown under (one pinned before its tracks
                // were merged into another album holds an alias of its key).
                let snapshot = self.snapshot.clone();
                let shown = |pin: &Pin| shown_pin(&snapshot, pin);
                restate_pins(&mut self.settings.pinned, shown);
                let live = self.live_pins();
                toggle_pin(&mut self.settings.pinned, shown(&pin), |p| live.contains(p));
            }
            // Asked first, as a playlist's deletion is (there is no undo).
            Action::DeleteSmart(name) => {
                self.dialog = Some(Dialog::DeleteSmart(name));
            }
            Action::EditSmart(name) => self.open_smart_editor(Some(&name)),
            Action::NewSmart => self.open_smart_editor(None),
            Action::RelinkMissing(song) => self.open_relink(Some(song)),
            Action::ShowDuplicates(song) => self.open_duplicates(song),
            Action::CorrectSongs(songs) => self.open_correct(songs),
            Action::Sort(key) => {
                let state = self.views.entry(self.nav.clone()).or_default();
                state.sort = match state.sort {
                    Some((current, true)) if current == key => Some((key, false)),
                    Some((current, false)) if current == key => None,
                    _ => Some((key, true)),
                };
            }
        }
    }

    fn track(&self, id: TrackId) -> Option<&Arc<Track>> {
        if Library::is_remote(id) {
            return self.remote.get(&id);
        }
        self.snapshot.get(id)
    }

    /// Remembers the window size, and saves the settings when they have changed (the
    /// size at most every few seconds).
    fn track_window_size(&mut self, ctx: &egui::Context) {
        // A phone's screen is not a window whose size is the user's choice, and not
        // every system tells a size at all (Android does not). Whether the settings
        // are saved must not hang on it: with an early return here for "no size",
        // nothing was ever saved on Android.
        // (Not the mini player's either: the size that is kept is the full window's.)
        if !self.phone_mode
            && self.mini.is_none()
            && let Some(rect) = ctx.input(|i| i.viewport().inner_rect)
        {
            // The size is kept as it is at a zoom of 100 %, which is how the window
            // is opened: the points the window reports are the zoomed ones, and a
            // window kept by those would come back smaller (or larger) by the zoom
            // at every start. The zoom itself is kept beside it.
            let zoom = ctx.zoom_factor();
            let size = [
                (rect.width() * zoom).round(),
                (rect.height() * zoom).round(),
            ];
            if self.settings.window_size != Some(size) && size[0] >= 100.0 && size[1] >= 100.0 {
                self.settings.window_size = Some(size);
            }
            let percent = ((zoom * 100.0).round() as u16).clamp(
                app::settings::MIN_ZOOM_PERCENT,
                app::settings::MAX_ZOOM_PERCENT,
            );
            if self.settings.zoom_percent != percent {
                self.settings.zoom_percent = percent;
            }
        }
        if self.settings == self.saved_settings {
            self.note_unsaved_settings(false);
            return;
        }
        // Preference changes are saved at once; a window being resized only now and then.
        let only_size_changed = Settings {
            window_size: self.saved_settings.window_size,
            ..self.settings.clone()
        } == self.saved_settings;
        if only_size_changed {
            if self.last_settings_save.elapsed() > Duration::from_secs(2) {
                self.persist_settings();
            }
            return;
        }
        // Not in the middle of a drag (a slider passes through dozens of values on its
        // way) and not many times a second: every save is a file written and synced.
        const SETTLE: Duration = Duration::from_millis(250);
        let dragging = ctx.input(|i| i.pointer.any_down());
        // How long until the next save may be made. (After one that failed, the time
        // of the last save lies ahead: the next try is seconds away, and the window
        // is woken for it then, not four times a second until then.)
        let now = Instant::now();
        let until_due = match self.last_settings_save.checked_duration_since(now) {
            Some(ahead) => ahead + SETTLE,
            None => SETTLE.saturating_sub(now.duration_since(self.last_settings_save)),
        };
        if dragging || !until_due.is_zero() {
            // Not written yet: a phone's app that leaves the screen now writes it
            // then (see `Core::save_unsaved_settings`).
            self.note_unsaved_settings(true);
            ctx.request_repaint_after(if dragging { SETTLE } else { until_due });
        } else {
            self.note_unsaved_settings(false);
            self.persist_settings();
        }
    }

    /// Tells the app's core whether the settings wait to be written, where something
    /// reads that: a phone's app saves them as it leaves the screen. A desktop app is
    /// not sent away, and is spared the bookkeeping.
    fn note_unsaved_settings(&self, unsaved: bool) {
        if crate::platform::PHONE {
            self.core
                .note_unsaved_settings(unsaved.then_some(&self.settings));
        }
    }

    /// Hands the settings to the writer thread if they changed since the last save (and
    /// are not already on their way). The file is written and synced there, not here.
    fn persist_settings(&mut self) {
        self.last_settings_save = Instant::now();
        if self.settings == self.saved_settings
            || self
                .settings_in_flight
                .as_ref()
                .is_some_and(|(_, sent)| *sent == self.settings)
        {
            return;
        }
        let bytes = match serde_json::to_vec_pretty(&self.settings) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!("could not encode settings: {e}");
                return;
            }
        };
        // The version's place among all that are written to the file, from any thread.
        self.settings_generation = crate::storage::settings::take_turn();
        let generation = self.settings_generation;
        self.settings_in_flight = Some((generation, self.settings.clone()));
        if !self.settings_writer.write(generation, bytes.clone()) {
            let result = crate::storage::settings::write_atomic_in_turn(
                &self.core.paths.settings_file(),
                &bytes,
                generation,
            );
            self.settings_written(generation, result);
        }
    }

    /// The writer's report on one version of the settings.
    fn settings_written(&mut self, generation: u64, result: std::io::Result<()>) {
        // A report on a version that a newer one replaced says nothing about the newer.
        if self
            .settings_in_flight
            .as_ref()
            .is_none_or(|(newest, _)| *newest != generation)
        {
            return;
        }
        let Some((_, settings)) = self.settings_in_flight.take() else {
            return;
        };
        match result {
            Ok(()) => {
                self.saved_settings = settings;
                self.settings_unsavable = false;
            }
            // Kept as unsaved, and tried again a little later (a full disk, a folder
            // made read-only): not every frame, and not given up on. The listener is
            // told, once for as long as it lasts: playlists kept as searches,
            // presets, profiles, folders and pins are in this file, and what cannot
            // be written is gone when the app is closed.
            Err(e) => {
                tracing::warn!("could not save settings: {e}");
                self.last_settings_save = Instant::now() + SETTINGS_RETRY;
                if !std::mem::replace(&mut self.settings_unsavable, true) {
                    self.warn_toast(self.s().notice_not_saved);
                }
            }
        }
    }

    /// Has the list of outputs brought up to date, now and then while it is looked at.
    fn refresh_devices(&mut self) {
        self.refresh_devices_from(crate::audio::output::list_output_devices);
    }

    /// The system is asked on a thread of its own: its sound service answers at once
    /// as a rule, and takes seconds when it is busy or has just started, for which the
    /// window must not stand still.
    fn refresh_devices_from(
        &mut self,
        ask: impl FnOnce() -> Vec<OutputDeviceInfo> + Send + 'static,
    ) {
        let lately = |at: Instant| at.elapsed() <= Duration::from_secs(2);
        if self.devices_asked || self.devices_checked.is_some_and(lately) {
            return;
        }
        let (events, core) = (self.events_tx.clone(), self.core.clone());
        let asked = std::thread::Builder::new()
            .name("oneum-outputs".into())
            .spawn(move || {
                // (An answer comes whatever happens: without one it is never asked
                // again.)
                let devices = app::panics::catch(ask).unwrap_or_default();
                let _ = events.send(AppEvent::Devices(devices));
                core.request_repaint();
            });
        self.devices_asked = asked.is_ok();
        // (No thread to be had: tried again later, not with every pass.)
        self.devices_checked = Some(Instant::now());
    }

    // ----- keyboard -------------------------------------------------------------------

    fn global_shortcuts(&mut self, ctx: &egui::Context) {
        let typing = ctx.text_edit_focused();
        // (A phone's keyboard is told when what is typed is a password: before it is
        // told that a field is typed into.)
        let secret = typing
            && ctx.memory(|m| m.focused())
                == Some(egui::Id::unique(network_folders::PASSWORD_FIELD));
        responder::set_text_input_secret(secret);
        responder::set_text_input_active(typing);
        // (A phone: the windowing library puts the keyboard away as soon as the UI
        // library names no field for it, and it names none for a field that is not
        // seen: one that lies outside what a form shows, if only for the frame in
        // which the form is laid out anew for the keyboard that comes up. The field
        // would lose the keyboard it was just given (on Android for good: the app
        // takes a keyboard that went for one the listener sent away). While a field
        // is typed into, one is always named. A field that is seen names itself
        // after this.)
        if typing && crate::platform::PHONE {
            ctx.output_mut(|output| {
                output.ime.get_or_insert(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Normal,
                    rect: egui::Rect::ZERO,
                    cursor_rect: egui::Rect::ZERO,
                    should_interrupt_composition: false,
                });
            });
        }
        let was_typing = std::mem::replace(&mut self.typing, typing);
        // (As the UI library remembers it from the frame before: what this frame
        // itself shows is not known yet.)
        let popup_open = egui::Popup::is_any_open(ctx);
        let popup_was_open = std::mem::replace(&mut self.popup_was_open, popup_open) || popup_open;
        self.widget_focused = !typing && ctx.memory(|m| m.focused()).is_some();
        if self.dialog.is_some() || self.form_open() {
            return;
        }
        // (Pressed, not held: a key that is held down sends its presses on and on,
        // and would pause and play in turn, and put away one thing after another.)
        let (space, escape) = ctx.input(|i| {
            (
                self.key_presses.pressed(i, egui::Key::Space),
                self.key_presses.pressed(i, egui::Key::Escape),
            )
        });
        // While letters are being typed to find a song, Space belongs to that title
        // ("come together"), not to play/pause.
        let finding = self.key_pane == KeyPane::List
            && self.views.get(&self.nav).is_some_and(|state| {
                !state.typeahead.is_empty()
                    && state
                        .typeahead_at
                        .is_some_and(|at| at.elapsed() < TYPEAHEAD_TIMEOUT)
            });
        // With a control focused, Space presses that control (egui does that itself).
        if space && !typing && !self.widget_focused && !finding && !popup_was_open {
            self.core.player.send(Command::TogglePlayPause);
        }
        if escape && self.phone_mode {
            // On the phone screens Escape is the system's Back. From a field that was
            // typed into, egui has taken the keyboard already (before the frame
            // starts): that is all the key does then.
            if !was_typing {
                self.phone_back(ctx);
            }
        } else if escape {
            // egui drops keyboard focus on Escape before the frame starts, so "was the
            // search field focused" has to come from the previous frame.
            let sheet_open = self.guide_open || self.eq_open || self.settings_open;
            if sheet_open && (was_typing || popup_was_open) {
                // The key was for what is in the sheet: it ended the typing into a
                // field (a number of the equalizer, say) or closed a menu of
                // choices. The sheet stays.
            } else if self.guide_open {
                self.guide_open = false;
            } else if self.eq_open {
                self.eq_open = false;
            } else if self.settings_open {
                self.close_settings_unless_editing();
            } else if self.search_had_focus
                && let Some(state) = self.views.get_mut(&self.nav)
            {
                state.query.clear();
            }
        }
    }

    /// A small badge following the pointer while songs are being dragged.
    fn drag_preview(&self, ctx: &egui::Context) {
        let Some(payload) = egui::DragAndDrop::payload::<DragTracks>(ctx) else {
            return;
        };
        let Some(pointer) = ctx.pointer_interact_pos() else {
            return;
        };
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        let dark = ctx.global_style().visuals.dark_mode;
        let ink = if dark {
            egui::Color32::from_rgb(0x14, 0x14, 0x18)
        } else {
            egui::Color32::WHITE
        };
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Tooltip,
            egui::Id::unique("drag-preview"),
        ));
        let galley = painter.layout_no_wrap(
            self.lang.song_count(payload.tracks.len()),
            theme::semibold(12.0),
            ink,
        );
        let rect = egui::Rect::from_min_size(
            pointer + egui::vec2(14.0, 12.0),
            galley.size() + egui::vec2(16.0, 8.0),
        );
        painter.rect_filled(rect, 10.0, theme::accent(dark));
        painter.galley(rect.min + egui::vec2(8.0, 4.0), galley, ink);
    }

    /// While files are dragged over the window, shows where they will go.
    fn drop_overlay(&self, ctx: &egui::Context) {
        if ctx.input(|i| i.raw.hovered_files.is_empty()) {
            return;
        }
        let rect = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("drop-overlay"),
        ));
        let dark = ctx.global_style().visuals.dark_mode;
        let accent = theme::accent(dark);
        painter.rect_filled(
            rect,
            0.0,
            egui::Color32::from_black_alpha(if dark { 150 } else { 90 }),
        );
        painter.rect_stroke(
            rect.shrink(14.0),
            14.0,
            egui::Stroke::new(2.5, accent),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            self.s().drop_hint,
            theme::semibold(20.0),
            egui::Color32::WHITE,
        );
    }

    /// Carries out the app-side steps of a verification script (see `automation`).
    fn run_automation(&mut self, ctx: &egui::Context) {
        let Some(automation) = self.automation.as_mut() else {
            return;
        };
        ctx.request_repaint_after(automation.poll_interval());
        let steps = std::mem::take(&mut automation.app_steps);
        for step in steps {
            match step {
                automation::AppStep::Shot(target) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::ScreenshotCallback::new(move |image| {
                            let [w, h] = image.size;
                            let bytes: Vec<u8> =
                                image.pixels.iter().flat_map(|p| p.to_array()).collect();
                            if let Some(buffer) =
                                image::RgbaImage::from_raw(w as u32, h as u32, bytes)
                            {
                                let tmp = target.with_extension("tmp.png");
                                if buffer.save(&tmp).is_ok() {
                                    let _ = std::fs::rename(&tmp, &target);
                                }
                            }
                        }),
                    ));
                }
                automation::AppStep::Dump(target) => {
                    // (There whole or not at all, as a picture is: the script reads it as
                    // soon as it is there.)
                    let tmp = target.with_extension("part.json");
                    if std::fs::write(&tmp, self.state_json(ctx).to_string()).is_ok() {
                        let _ = std::fs::rename(&tmp, &target);
                    }
                    self.perf.max_frame_ms = 0.0;
                    self.perf.max_rows_build_ms = 0.0;
                }
                automation::AppStep::Open(path) => self.open_paths(vec![path]),
                automation::AppStep::Volume(v) => self.core.player.send(Command::SetVolume(v)),
                automation::AppStep::OsKey(code, cmd, shift, alt) => {
                    if !crate::platform::testing::post_key(code, cmd, shift, alt) {
                        tracing::warn!("oskey: no key window");
                    }
                }
                automation::AppStep::MenuKey(code, cmd, shift, alt) => {
                    let taken = crate::platform::testing::menu_key(code, cmd, shift, alt);
                    self.menu_keys.push(taken);
                }
                automation::AppStep::InputSource(id) => {
                    crate::platform::testing::select_input_source(&id);
                }
                automation::AppStep::Menu(id) => {
                    // The playback commands of the menu go straight to the player.
                    let playback = match id.as_str() {
                        "stop_after_current" => Some(MenuAction::StopAfterCurrent),
                        "repeat_section" => Some(MenuAction::RepeatSection),
                        "sleep_off" => Some(MenuAction::SleepTimer(0)),
                        "sleep_15" => Some(MenuAction::SleepTimer(15)),
                        "sleep_90" => Some(MenuAction::SleepTimer(90)),
                        "seek_forward" => Some(MenuAction::SeekForward),
                        "seek_back" => Some(MenuAction::SeekBack),
                        _ => None,
                    };
                    if let (Some(action), Some(dispatch)) = (playback, self.menu_dispatch.clone()) {
                        dispatch(action);
                        continue;
                    }
                    // Shuffling by stars, switched as the playback settings switch it.
                    if id == "shuffle_by_rating" {
                        self.settings.shuffle_by_rating = !self.settings.shuffle_by_rating;
                        self.core
                            .player
                            .send(Command::SetShuffleByRating(self.settings.shuffle_by_rating));
                        continue;
                    }
                    // Crossfade between songs, in seconds (as the playback settings set it).
                    if let Some(secs) = id.strip_prefix("crossfade ") {
                        if let Ok(secs) = secs.parse::<u8>() {
                            self.settings.crossfade_secs =
                                secs.min(app::settings::MAX_CROSSFADE_SECS);
                            self.core
                                .player
                                .send(Command::SetCrossfade(self.settings.crossfade_secs));
                        }
                        continue;
                    }
                    // Lyrics from the internet, on and off (as the settings switch
                    // them), and a stand-in for the lyrics service: a verification run
                    // asks nothing of the real one.
                    if id == "online_lyrics" {
                        self.set_online_lyrics(!self.settings.online_lyrics);
                        continue;
                    }
                    if let Some(base) = id.strip_prefix("lyrics_service ") {
                        // (A lookup that is out keeps the one it began with: that one
                        // asks nothing more, whatever the setting becomes.)
                        self.lyrics_source.set_allowed(false);
                        self.lyrics_source = Arc::new(crate::library::online_lyrics::Source::new(
                            &self.core.paths.cache_dir,
                            base,
                        ));
                        self.lyrics_source.set_allowed(self.settings.online_lyrics);
                        self.extras = None;
                        continue;
                    }
                    // How the output is used, as the playback settings set it: a
                    // switch flipped (`output match_rate|exclusive|memory|upsample`),
                    // the upsampling filter (`filter sharp|slow|minimum`), and the
                    // device by a part of its name (`output_device <text>`, or
                    // `output_device default`).
                    if let Some(option) = id.strip_prefix("output ") {
                        let output = &mut self.settings.output;
                        match option {
                            "match_rate" => output.match_sample_rate = !output.match_sample_rate,
                            "exclusive" => output.exclusive = !output.exclusive,
                            "memory" => output.memory_playback = !output.memory_playback,
                            "upsample" => output.upsample = !output.upsample,
                            _ => {}
                        }
                        self.core
                            .player
                            .send(Command::SetOutput(self.settings.output));
                        continue;
                    }
                    if let Some(name) = id.strip_prefix("filter ") {
                        if let Some(filter) = crate::audio::upsample::Filter::named(name) {
                            self.settings.output.filter = filter;
                            self.core
                                .player
                                .send(Command::SetOutput(self.settings.output));
                        }
                        continue;
                    }
                    if let Some(name) = id.strip_prefix("output_device ") {
                        let devices = crate::audio::output::list_output_devices();
                        let wanted = (name != "default")
                            .then(|| devices.iter().find(|d| d.name.contains(name)))
                            .flatten()
                            .map(|device| device.id.clone());
                        if name == "default" || wanted.is_some() {
                            self.settings.output_device = wanted;
                            self.core.player.send(Command::SetOutputDevice(
                                self.settings.output_device.clone(),
                            ));
                        }
                        continue;
                    }
                    // The sound settings of the device the sound goes to, as the
                    // switch under the device does it: its own (`device_sound own`)
                    // or the shared ones (`device_sound shared`); and those of
                    // another device taken away, by a part of its name
                    // (`device_sound forget <text>`).
                    if let Some(what) = id.strip_prefix("device_sound ") {
                        match what {
                            "own" => self.set_device_own_sound(true),
                            "shared" => self.set_device_own_sound(false),
                            other => {
                                let device = other.strip_prefix("forget ").and_then(|name| {
                                    self.settings
                                        .device_sounds
                                        .iter()
                                        .find(|device| device.name.contains(name))
                                        .map(|device| device.id.clone())
                                });
                                if let Some(device) = device {
                                    self.forget_device_sound(&device);
                                }
                            }
                        }
                        continue;
                    }
                    // Room correction, as its card does it: a file imported, the
                    // switch flipped, the filter taken away.
                    if let Some(path) = id.strip_prefix("room_import ") {
                        self.import_room(Path::new(path));
                        continue;
                    }
                    if id == "room_toggle" {
                        let on = self.settings.room.as_ref().is_some_and(|room| room.enabled);
                        self.set_room_enabled(!on);
                        continue;
                    }
                    if id == "room_remove" {
                        self.remove_room();
                        continue;
                    }
                    // Virtual speakers, as their switch in the playback settings.
                    if id == "spatial_toggle" {
                        self.set_spatial(!self.settings.spatial);
                        continue;
                    }
                    // Crossfeed for headphones, as the playback settings set it:
                    // "crossfeed Off", "Light", "Medium" or "Strong".
                    if let Some(strength) = id.strip_prefix("crossfeed ") {
                        use crate::audio::crossfeed::Crossfeed;
                        let strength = match strength {
                            "Off" => Some(Crossfeed::Off),
                            "Light" => Some(Crossfeed::Light),
                            "Medium" => Some(Crossfeed::Medium),
                            "Strong" => Some(Crossfeed::Strong),
                            _ => None,
                        };
                        if let Some(strength) = strength {
                            self.settings.crossfeed = strength;
                            self.core.player.send(Command::SetCrossfeed(strength));
                        }
                        continue;
                    }
                    // Playback speed, in percent (as the playback settings set it).
                    if let Some(percent) = id.strip_prefix("speed ") {
                        if let Ok(percent) = percent.parse::<u16>() {
                            self.settings.speed_percent = crate::audio::pace::speed_of(percent);
                            self.core
                                .player
                                .send(Command::SetSpeed(self.settings.speed_percent));
                        }
                        continue;
                    }
                    // Stars for the song that is playing.
                    if let Some(stars) = id.strip_prefix("rate_current ") {
                        if let (Some(current), Ok(stars)) = (self.player.current, stars.parse()) {
                            self.apply(Action::SetRating(vec![current.track_id], stars));
                        }
                        continue;
                    }
                    // The library's own data, to a file and from one.
                    if let Some(path) = id.strip_prefix("data_export ") {
                        self.write_library_data(PathBuf::from(path), false);
                        continue;
                    }
                    if let Some(path) = id.strip_prefix("data_import ") {
                        self.import_library_data(PathBuf::from(path));
                        continue;
                    }
                    // A playlist by its name, as a click in the sidebar opens it.
                    if let Some(name) = id.strip_prefix("open_playlist ") {
                        let found = self.playlists.iter().find(|p| p.name == name);
                        if let Some(playlist) = found.map(|p| p.id) {
                            self.go(Nav::Playlist(playlist));
                        }
                        continue;
                    }
                    // A copy of the library now, and the newest one taken in.
                    if id == "backup_make" {
                        let searches = self.searches_to_write();
                        self.edit(move |library| {
                            let now = crate::library::unix_now();
                            if let Err(error) = library.back_up(now, &searches) {
                                tracing::warn!("the library could not be copied: {error}");
                            }
                            None
                        });
                        continue;
                    }
                    if id == "backup_restore" {
                        if let Some(backup) = self.core.library.backups().into_iter().next() {
                            self.bring_back(backup);
                        }
                        continue;
                    }
                    // Importing a correction file, and switching the correction off.
                    if let Some(path) = id.strip_prefix("correction_import ") {
                        self.import_correction(Path::new(path));
                        continue;
                    }
                    // Selecting a profile by name (as the pop-up in Settings does).
                    if let Some(name) = id.strip_prefix("correction_select ") {
                        // A name that is no profile leaves the selection as it was.
                        let previous = self.settings.correction.replace(name.to_string());
                        match self.settings.active_correction().cloned() {
                            Some(profile) => {
                                self.core.player.send(Command::SetCorrection(Some(profile)));
                            }
                            None => self.settings.correction = previous,
                        }
                        continue;
                    }
                    // Making a correction profile on screen, as its buttons do: begun
                    // anew, a band added, saved, given up.
                    if id == "correction_edit_new" {
                        self.peq_edit_begin(false);
                        continue;
                    }
                    if let Some(band) = id.strip_prefix("correction_edit_band ") {
                        let numbers: Vec<f32> = band
                            .split_whitespace()
                            .filter_map(|n| n.parse().ok())
                            .collect();
                        if let (Some(edit), [hz, gain_db, q]) =
                            (self.peq_edit.as_mut(), numbers.as_slice())
                        {
                            edit.profile.filters.push(crate::audio::PeqFilter {
                                kind: crate::audio::PeqKind::Peak,
                                hz: *hz,
                                gain_db: *gain_db,
                                q: *q,
                            });
                        }
                        self.peq_edit_listen();
                        continue;
                    }
                    if id == "correction_edit_save" {
                        self.peq_edit_save();
                        continue;
                    }
                    if id == "correction_edit_cancel" {
                        self.peq_edit_cancel();
                        continue;
                    }
                    if id == "correction_off" {
                        self.settings.correction = None;
                        self.core.player.send(Command::SetCorrection(None));
                        continue;
                    }
                    // The button that writes the library's data to a file the user
                    // chooses the place of: on a phone, the system's save sheet.
                    if id == "data_export_ask" {
                        self.pick_data_export();
                        continue;
                    }
                    // The button of a phone's empty library that asks for the right to
                    // read music (Android: the system's question).
                    if id == "storage_allow" {
                        files::ask_storage_access();
                        continue;
                    }
                    // Play or pause, as the player's button does; the next song and
                    // the one before, as its buttons (also where no menu bar is).
                    if id == "play_pause" {
                        self.core.player.send(Command::TogglePlayPause);
                        continue;
                    }
                    if id == "next" || id == "previous" {
                        let command = match id.as_str() {
                            "next" => Command::Next,
                            _ => Command::Previous,
                        };
                        self.core.player.send(command);
                        continue;
                    }
                    // The button of the phone's empty library that adds the sample music.
                    if id == "sample_music" {
                        self.add_sample_music();
                        continue;
                    }
                    // The button that shows or hides the chosen profile's values.
                    if id == "correction_values" {
                        self.correction_values_open = !self.correction_values_open;
                        continue;
                    }
                    // The buttons of the loudness card in Settings.
                    match id.as_str() {
                        "loudness_start" => {
                            self.core.library.measure_loudness();
                            continue;
                        }
                        "loudness_stop" => {
                            self.core.library.cancel_loudness();
                            continue;
                        }
                        "loudness_forget" => {
                            self.core.library.forget_loudness();
                            continue;
                        }
                        "check_start" => {
                            self.core.library.check_files();
                            continue;
                        }
                        "check_show_damaged" => {
                            self.show_search(Nav::Songs, "check:damaged");
                            continue;
                        }
                        "go_folders" => {
                            self.go(Nav::Folder(PathBuf::new()));
                            continue;
                        }
                        "go_first_folder" => {
                            if let Some(root) = self.core.library.roots().first() {
                                self.go(Nav::Folder(root.path.clone()));
                            }
                            continue;
                        }
                        "go_stats" => {
                            self.go(Nav::Stats);
                            continue;
                        }
                        "go_songs" => {
                            self.go(Nav::Songs);
                            continue;
                        }
                        // The periods of the statistics page that are years of the
                        // calendar, and the one it opens with.
                        "stats_this_year" => {
                            self.stats_period = stats_view::Period::ThisYear;
                            continue;
                        }
                        "stats_last_year" => {
                            self.stats_period = stats_view::Period::LastYear;
                            continue;
                        }
                        "stats_month" => {
                            self.stats_period = stats_view::Period::Month;
                            continue;
                        }
                        "go_first_album" => {
                            if let Some(album) = self.snapshot.albums().first() {
                                self.go(Nav::Album(album.key));
                            }
                            continue;
                        }
                        "pin_first_album" => {
                            if let Some(album) = self.snapshot.albums().first() {
                                let pin = Pin::Album(album.key);
                                self.apply(Action::TogglePin(pin));
                            }
                            continue;
                        }
                        _ => {}
                    }
                    // The windows of duplicates and of corrections, as their
                    // controls do it (see `duplicates_script`, `correct_script`).
                    if let Some(command) = id.strip_prefix("dup ") {
                        self.duplicates_script(command);
                        continue;
                    }
                    if let Some(command) = id.strip_prefix("correct ") {
                        self.correct_script(command);
                        continue;
                    }
                    let request = match id.as_str() {
                        "song_play" => Some(UiRequest::SongPlay),
                        "song_play_next" => Some(UiRequest::SongPlayNext),
                        "song_play_similar" => Some(UiRequest::SongPlaySimilar),
                        "song_add_to_queue" => Some(UiRequest::SongAddToQueue),
                        "song_toggle_favorite" => Some(UiRequest::SongToggleFavorite),
                        "song_info" => Some(UiRequest::SongInfo),
                        "toggle_mute" => Some(UiRequest::ToggleMute),
                        "new_smart_playlist" => Some(UiRequest::NewSmartPlaylist),
                        "relink_missing" => Some(UiRequest::RelinkMissing),
                        "show_duplicates" => Some(UiRequest::Duplicates),
                        "song_correct" => Some(UiRequest::SongCorrect),
                        "playlist_rename" => Some(UiRequest::PlaylistRename),
                        "playlist_delete" => Some(UiRequest::PlaylistDelete),
                        "toggle_queue" => Some(UiRequest::ToggleQueue),
                        "toggle_info" => Some(UiRequest::ToggleInfo),
                        "toggle_meter" => Some(UiRequest::ToggleMeter),
                        "mini_player" => Some(UiRequest::MiniPlayer),
                        "equalizer" => Some(UiRequest::Equalizer),
                        "go_to_current" => Some(UiRequest::GoToCurrent),
                        "user_guide" => Some(UiRequest::UserGuide),
                        "settings" => Some(UiRequest::Settings),
                        "new_playlist" => Some(UiRequest::NewPlaylist),
                        "find" => Some(UiRequest::Find),
                        _ => None,
                    };
                    match request {
                        Some(request) => self.handle_request(request),
                        None => tracing::warn!("menu: unknown id"),
                    }
                }
                automation::AppStep::Network(words) => self.network_script(&words),
                automation::AppStep::Accessibility { tap, said } => {
                    #[cfg(all(
                        target_os = "android",
                        any(debug_assertions, feature = "automation")
                    ))]
                    crate::platform::android::a11y::ask(&said, tap);
                    #[cfg(not(all(
                        target_os = "android",
                        any(debug_assertions, feature = "automation")
                    )))]
                    let _ = (tap, said);
                }
                automation::AppStep::FailMeters => self.phone.fail_meters(),
                automation::AppStep::RestoreRemoved => self.core.library.restore_removed(),
                automation::AppStep::CopyReport => {
                    let report = self.error_report();
                    self.copy_text(ctx, report);
                }
                automation::AppStep::Intent(words) => {
                    #[cfg(all(target_os = "ios", any(debug_assertions, feature = "automation")))]
                    crate::platform::ios::intents::testing::perform(&words);
                    let _ = words;
                }
                automation::AppStep::LoseDevice { told } => renderer::lose_device(told),
                automation::AppStep::Activate => window::show_main_window(),
                automation::AppStep::Front => window::order_front_without_activating(),
                automation::AppStep::Back => window::send_back(),
                automation::AppStep::Hide => window::hide_main_window(),
                automation::AppStep::Resize(w, h) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h)));
                }
                automation::AppStep::Quit => {
                    self.shutdown();
                    std::process::exit(0);
                }
            }
        }
    }

    /// Machine-readable summary of what the app currently shows (for verification scripts).
    fn state_json(&mut self, ctx: &egui::Context) -> serde_json::Value {
        // (Written before the pass draws: the rows of the list that is shown are made
        // what they are for the library now, as drawing would. A row names what it
        // shows by its place in the library: see `ListState::rows_as_of`.)
        let nav = self.nav.clone();
        self.ensure_rows(&nav);
        let info_song = self.info_song();
        let p = &self.player;
        let title = |id: TrackId| self.track(id).map(|t| t.title.clone());
        let view = self.views.get(&self.nav);
        let scan = self.core.library.scan_status();
        let mut state = serde_json::json!({
            "nav": format!("{:?}", self.nav),
            "library_tracks": self.snapshot.len(),
            "albums": self.snapshot.albums().len(),
            "artists": self.snapshot.artists().len(),
            "playlists": self.playlists.iter().map(|p| (p.name.clone(), p.item_count)).collect::<Vec<_>>(),
            "scan_running": scan.running,
            "rows": view.map_or(0, |v| v.rows.len()),
            "first_rows": view.map_or_else(Vec::new, |v| {
                v.rows.iter().take(8).filter_map(|r| match self.nav {
                    Nav::Albums | Nav::Artist(_) => self.snapshot.albums().get(r.idx as usize).map(|a| a.title.clone()),
                    Nav::Artists => self.snapshot.artists().get(r.idx as usize).map(|a| a.name.clone()),
                    Nav::Genres | Nav::Composers => self.nav.lists_names().and_then(|kind| self.names.of(kind).get(r.idx as usize)).map(|n| n.name.clone()),
                    _ => self.snapshot.tracks.get(r.idx as usize).map(|t| t.title.clone()),
                }).collect()
            }),
            "query": view.map_or("", |v| v.query.as_str()),
            "selected": view.map_or(0, |v| v.selection.len()),
            "state": format!("{:?}", p.state),
            "current": p.current.and_then(|c| title(c.track_id)),
            "position_ms": p.position_now_ms(),
            "duration_ms": p.current.map(|c| c.duration_ms),
            "volume": p.volume,
            "shuffle": p.shuffle,
            "repeat": format!("{:?}", p.repeat),
            "queue": p.queue.iter().take(12).filter_map(|i| title(i.track)).collect::<Vec<_>>(),
            "queue_len": p.queue.len(),
            "queue_index": p.queue_index,
            "underruns": p.underruns,
            "start_latency_ms": p.last_start_latency_ms,
            "output_device": p.output_device,
            "output_rate": p.output_sample_rate,
            "source": p.source.as_ref().map(|s| format!("{} {}Hz {}ch", s.codec, s.sample_rate, s.channels)),
            "output_bits": p.output.as_ref().and_then(|o| o.hardware_bits).map(|(bits, _)| bits),
            "exclusive": p.output.as_ref().is_some_and(|o| o.exclusive),
            "in_memory": p.source.as_ref().is_some_and(|s| s.in_memory),
            "match_sample_rate": p.output_settings.match_sample_rate,
            "device_lost": p.device_lost,
            "toast": self.toast.as_ref().or(self.alert.as_ref()).map(|t| t.text.clone()),
            "dialog_open": self.dialog.is_some(),
            "settings_open": self.settings_open,
            "right_panel": format!("{:?}", self.settings.right_panel),
            "lang": format!("{:?}", self.lang),
            "dark": ctx.global_style().visuals.dark_mode,
            "text_focus": ctx.text_edit_focused(),
            "window_visible": window::is_main_window_visible(),
            "input_source": crate::platform::testing::current_input_source(),
            "pixels_per_point": ctx.pixels_per_point(),
            "window_size": ctx.input(|i| i.viewport().inner_rect).map(|r| [r.width(), r.height()]),
        });
        // (Added here: the list above is as long as the macro takes.)
        state["zoom"] = serde_json::json!(ctx.zoom_factor());
        // The device the sound goes to, whether the settings in force are its own,
        // which devices have their own, and which outputs are connected.
        state["device_sound"] = serde_json::json!({
            "device": self.sound_device.as_ref().map(|device| device.name.clone()),
            "player_device": p.sound_device.as_ref().map(|device| device.name.clone()),
            "own": self.device_has_own_sound(),
            "with_own": self.settings.device_sounds.iter().map(|d| d.name.clone()).collect::<Vec<_>>(),
            "shown": self.sound_settings_shown(),
            "output": self.signal_path().map(|path| format!("{} · {}", path.device, path.format)),
            "outputs": crate::audio::output::list_output_devices()
                .into_iter()
                .map(|device| device.name)
                .collect::<Vec<_>>(),
        });
        // Where the keyboard is (a test walks to a button with Tab and presses it).
        state["focus_rect"] = ctx
            .memory(|m| m.focused())
            .and_then(|id| ctx.read_response(id))
            .map_or(serde_json::Value::Null, |r| {
                serde_json::json!([r.rect.min.x, r.rect.min.y, r.rect.max.x, r.rect.max.y])
            });
        state["network"] = self.network_state();
        state["removed_songs"] = serde_json::json!(self.core.library.removed_count());
        state["memory"] = serde_json::json!(memory::read().to_string());
        state["adapter"] = serde_json::json!(renderer::adapter());
        state["graphics_errors"] = serde_json::json!(renderer::errors());
        state["section"] = serde_json::json!(p.section.map(|s| (s.from_ms, s.to_ms)));
        state["crossfade_secs"] = serde_json::json!(p.crossfade_secs);
        state["speed_percent"] = serde_json::json!(p.speed_percent);
        state["mini"] = serde_json::json!(self.mini.is_some());
        state["correction_editing"] = serde_json::json!(
            self.peq_edit
                .as_ref()
                .map(|edit| (edit.profile.name.clone(), edit.profile.filters.len()))
        );
        // The values of the chosen profile as Settings lists them (where they are shown).
        state["correction_values"] =
            serde_json::json!(self.correction_values_shown().map(|profile| {
                serde_json::json!({
                    "name": profile.name,
                    "preamp": settings_window::gain_text(profile.preamp_db),
                    "bands": profile
                        .filters
                        .iter()
                        .map(|band| settings_window::band_texts(self.s(), band))
                        .collect::<Vec<_>>(),
                })
            }));
        state["current_rating"] = serde_json::json!(
            p.current
                .and_then(|c| self.snapshot.get(c.track_id))
                .map(|t| t.rating)
        );
        state["current_favorite"] = serde_json::json!(
            p.current
                .and_then(|c| self.snapshot.get(c.track_id))
                .map(|t| t.favorite)
        );
        state["current_path"] = serde_json::json!(
            p.current
                .and_then(|c| self.track(c.track_id))
                .map(|t| t.path.to_string_lossy().into_owned())
        );
        // Added piecewise: one big `json!` literal exceeds the macro recursion limit.
        let shown = self.toast.as_ref().or(self.alert.as_ref());
        state["toast_action"] = serde_json::json!(
            shown
                .and_then(|t| t.action.as_ref())
                .map(|(label, _)| label.clone())
        );
        state["alert"] = serde_json::json!(self.alert.as_ref().map(|t| t.text.clone()));
        state["key_pane"] = serde_json::json!(format!("{:?}", self.key_pane));
        state["renaming"] =
            serde_json::json!(self.renaming.as_ref().map(|(_, text, _)| text.clone()));
        state["queue_selected"] = serde_json::json!(self.queue_selection.len());
        state["settings_tab"] = serde_json::json!(format!("{:?}", self.settings_tab));
        state["show_remaining_time"] = serde_json::json!(self.settings.show_remaining_time);
        state["selected_titles"] = serde_json::json!(
            self.views
                .get(&self.nav)
                .map(|state| {
                    state
                        .rows
                        .iter()
                        .filter(|r| state.selection.contains(&r.key))
                        .filter_map(|r| self.snapshot.tracks.get(r.idx as usize))
                        .map(|t| t.title.clone())
                        .take(5)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        );
        // The song the info panel shows (or would, were it open).
        state["info_title"] = serde_json::json!(info_song.and_then(title));
        state["theme"] = serde_json::json!(format!("{:?}", self.settings.theme));
        state["show_format_column"] = serde_json::json!(self.settings.show_format_column);
        state["replaygain"] = serde_json::json!(format!(
            "{:?} {:+.1} {}",
            self.settings.replaygain.mode,
            self.settings.replaygain.preamp_db,
            self.settings.replaygain.prevent_clipping
        ));
        state["guide_open"] = serde_json::json!(self.guide_open);
        state["eq_open"] = serde_json::json!(self.eq_open);
        state["radio"] = serde_json::json!(p.radio);
        state["stop_after_current"] = serde_json::json!(p.stop_after_current);
        state["sleep_in_s"] = serde_json::json!(
            p.sleep_at
                .map(|at| at.saturating_duration_since(Instant::now()).as_secs())
        );
        state["columns"] = serde_json::json!({
            "format": self.settings.show_format_column,
            "year": self.settings.list_columns.year,
            "genre": self.settings.list_columns.genre,
            "plays": self.settings.list_columns.plays,
            "added": self.settings.list_columns.added,
            "last_played": self.settings.list_columns.last_played,
        });
        state["smart_editor"] = self.smart_editor_state();
        state["relink"] = self.relink_state();
        state["duplicates"] = self.duplicates_state();
        state["backups"] = self.backups.state();
        state["correct"] = self.correct_state();
        // (Of the notice that shows now, if it has a button.)
        let has_button = self
            .toast
            .as_ref()
            .or(self.alert.as_ref())
            .is_some_and(|toast| toast.action.is_some());
        state["toast_button"] =
            serde_json::json!(self.toast_button_at.filter(|_| has_button).map(|at| [
                at.left(),
                at.top(),
                at.width(),
                at.height()
            ]));
        state["smart_playlists"] = serde_json::json!(
            self.settings
                .smart_playlists
                .iter()
                .map(|p| (p.name.clone(), p.query.clone()))
                .collect::<Vec<_>>()
        );
        state["sample_music"] = serde_json::json!(crate::platform::files::sample_music().is_some());
        state["correction"] = serde_json::json!({
            "selected": self.settings.correction,
            "applied": p.correction,
            "profiles": self.settings.corrections.iter().map(|c| (c.name.clone(), c.filters.len())).collect::<Vec<_>>(),
            "builtin": crate::audio::peq::builtin_profiles().len(),
        });
        state["app_active"] = serde_json::json!(crate::platform::testing::app_is_active());
        state["menu_keys"] = serde_json::json!(self.menu_keys);
        let loudness = self.core.library.loudness_status();
        state["loudness"] = serde_json::json!({
            "running": loudness.running,
            "total": loudness.total,
            "done": loudness.done,
            "failed": loudness.failed,
            "measured": self.snapshot.tracks.iter().filter(|t| t.measured.is_some()).count(),
            "waiting": crate::library::songs_to_measure(&self.snapshot.tracks),
        });
        let check = self.core.library.check_status();
        let checked: Vec<_> = self
            .snapshot
            .tracks
            .iter()
            .filter_map(|t| t.check)
            .collect();
        state["check"] = serde_json::json!({
            "running": check.running,
            "total": check.total,
            "done": check.done,
            "checked": checked.len(),
            "damaged": checked.iter().filter(|c| c.verdict == crate::model::CheckVerdict::Damaged).count(),
            "verified": checked.iter().filter(|c| c.verdict == crate::model::CheckVerdict::Verified).count(),
            "with_dr": checked.iter().filter(|c| c.dr.is_some()).count(),
        });
        state["pinned"] = serde_json::json!(self.settings.pinned.len());
        state["stats"] = serde_json::json!(self.stats_summary_for_dump());
        state["utc_offset_secs"] = serde_json::json!(crate::platform::clock::utc_offset_secs());
        state["subfolders"] = serde_json::json!(
            self.folder_children
                .as_ref()
                .map_or(0, |(_, _, entries)| entries.len())
        );
        state["shuffle_by_album"] = serde_json::json!(self.settings.shuffle_by_album);
        state["shuffle_by_rating"] = serde_json::json!(self.settings.shuffle_by_rating);
        let (textures, pending, uploads) = self.art.counts();
        state["art"] = serde_json::json!({
            "textures": textures,
            "pending": pending,
            "uploads": uploads,
        });
        if self.phone_mode {
            state["phone"] = self.phone.describe();
            let (full, safe) = (ctx.viewport_rect(), ctx.content_rect());
            state["screen"] = serde_json::json!({
                "full": [full.left(), full.top(), full.right(), full.bottom()],
                "safe": [safe.left(), safe.top(), safe.right(), safe.bottom()],
            });
        }
        // Where TalkBack is (Android): what the node it is on says.
        #[cfg(target_os = "android")]
        {
            state["talkback_on"] = serde_json::json!(crate::platform::android::a11y::talkback_on());
            state["talkback_tree"] =
                serde_json::json!(crate::platform::android::a11y::told_texts());
            // (The language the app speaks, which on a phone follows the system's.)
            state["language"] = serde_json::json!(match self.lang {
                crate::i18n::Lang::Ko => "ko",
                crate::i18n::Lang::En => "en",
            });
            // Which of the two builds this is: the one for Google Play cannot be
            // given all files access, and does not offer it.
            state["all_files_offered"] =
                serde_json::json!(crate::platform::files::offers_all_files_access());
            state["all_files_access"] =
                serde_json::json!(crate::platform::files::has_all_files_access());
        }
        // What an iPhone's widgets would read now (the song the app left for them).
        #[cfg(all(target_os = "ios", any(debug_assertions, feature = "automation")))]
        {
            state["widgets"] = match crate::platform::ios::widget::left() {
                Some((song, cover)) => serde_json::json!({
                    "song": serde_json::from_str::<serde_json::Value>(&song).ok(),
                    "cover": cover,
                }),
                None => serde_json::Value::Null,
            };
            state["intents"] = serde_json::json!(crate::platform::ios::intents::testing::answers());
        }
        state["crossfeed"] = serde_json::json!(format!("{:?}", p.crossfeed));
        state["rediscover"] = serde_json::json!(format!("{:?}", self.rediscover));
        let details = self.extras.as_ref().and_then(|e| e.details.as_ref());
        let lyrics = details.and_then(|d| d.lyrics.as_ref());
        state["lyrics"] = serde_json::json!({
            "chars": lyrics.map(|l| l.plain.chars().count()),
            "timed_lines": lyrics.and_then(|l| l.timed.as_ref()).map(Vec::len),
            "current_line": lyrics.and_then(|l| l.line_at(p.position_now_ms())),
            "online": self.settings.online_lyrics,
            "found_online": details.is_some_and(|d| d.lyrics_online),
            "seeking": self.seeking_lyrics(),
        });
        state["credits"] = serde_json::json!(details.map(|d| {
            d.credits
                .iter()
                .map(|c| format!("{:?}: {}", c.role, c.names.join(", ")))
                .collect::<Vec<_>>()
        }));
        state["versions"] = serde_json::json!(
            self.extras
                .as_ref()
                .map_or(0, panels::Extras::version_count)
        );
        state["eq"] = serde_json::json!({
            "enabled": self.settings.eq.enabled,
            "active": p.eq.is_active(),
            "preamp_db": self.settings.eq.preamp_db,
            "gains_db": self.settings.eq.gains_db,
            "player_gains_db": p.eq.gains_db,
            "preset": match equalizer::matching_preset(&self.settings.eq, &self.settings.eq_presets) {
                Some(equalizer::PresetRef::Builtin(i)) => crate::audio::eq::BUILTIN_PRESETS[i].id.to_string(),
                Some(equalizer::PresetRef::User(i)) => format!("user:{}", self.settings.eq_presets[i].name),
                None => "custom".to_string(),
            },
            "user_presets": self.settings.eq_presets.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        });
        state["licenses_shown"] = serde_json::json!(self.settings_open && self.licenses_shown);
        state["player_stuck"] = serde_json::json!(self.player_stuck);
        state["spectrum_peak_hz"] = serde_json::json!(self.spectrum.loudest_band_hz());
        state["dither_bits"] = serde_json::json!(p.dither_bits);
        state["peak_limited_frames"] = serde_json::json!(p.peak_limited_frames);
        state["meter_visible"] = serde_json::json!(self.settings.show_meter);
        state["meter"] = serde_json::json!({
            "position": [self.meter.needles[0].position, self.meter.needles[1].position],
            "vu": [
                meter::reading(self.meter.needles[0].position),
                meter::reading(self.meter.needles[1].position),
            ],
            "peak": [self.meter.peak_lit(0), self.meter.peak_lit(1)],
        });
        // What is done to the samples of the song that plays, stage by stage.
        state["signal_path"] = serde_json::json!(self.signal_path().map(|path| {
            path.stages
                .iter()
                .map(|stage| format!("{}: {}", stage.name, stage.detail))
                .collect::<Vec<_>>()
        }));
        state["room"] = serde_json::json!({
            "kept": self.settings.room.as_ref().map(|room| room.name.clone()),
            "enabled": self.settings.room.as_ref().is_some_and(|room| room.enabled),
            "applied": p.room.as_ref().map(|(name, _)| name.clone()),
            "kept_in_file": self.core.paths.room_file().exists(),
        });
        state["spatial"] = serde_json::json!({
            "on": self.settings.spatial,
            "applied": p.spatial,
        });
        state["output_options"] = serde_json::json!({
            "match_sample_rate": self.settings.output.match_sample_rate,
            "exclusive": self.settings.output.exclusive,
            "memory_playback": self.settings.output.memory_playback,
            "upsample": self.settings.output.upsample,
            "filter": format!("{:?}", self.settings.output.filter),
        });
        state["perf"] = serde_json::json!({
            "first_frame_ms": self.perf.first_frame_ms,
            "last_frame_ms": self.perf.last_frame_ms,
            "max_frame_ms": self.perf.max_frame_ms,
            "frames": self.perf.frames,
            "last_rows_build_ms": self.perf.last_rows_build_ms,
            "max_rows_build_ms": self.perf.max_rows_build_ms,
        });
        state
    }

    fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        // Edits that were made go in before the library closes.
        self.edits.finish(QUIT_PATIENCE);
        // The writer finishes the settings it has; whatever is still unsaved after that
        // (it failed, or the writer is stuck) is written here, the last thing it does.
        self.persist_settings();
        self.settings_writer.finish(QUIT_PATIENCE);
        while let Ok(event) = self.events_rx.try_recv() {
            if let AppEvent::SettingsWritten(generation, result) = event {
                self.settings_written(generation, result);
            }
        }
        if self.settings != self.saved_settings
            && let Err(e) = crate::storage::settings::save_json_atomic(
                &self.core.paths.settings_file(),
                &self.settings,
            )
        {
            tracing::warn!("could not save settings when quitting: {e}");
        }
        app::remove_media_session();
        self.menu = None;
        self.core.shutdown();
        tracing::info!("OnEum stopped");
    }
}

/// Whether music is on its way out (playing, or about to: loading, seeking).
fn sounding(state: PlayState) -> bool {
    matches!(
        state,
        PlayState::Playing | PlayState::Loading | PlayState::Seeking
    )
}

/// A run that cannot draw any more (Android): the note for the run that follows is
/// written and the app is asked to be opened again in a new process, where the music
/// goes on. Where that is not to be (it happened twice in a row) or cannot be, a line
/// of the system says what happened. The caller saves what the app keeps and ends the
/// process.
#[cfg(target_os = "android")]
fn start_anew_after_loss(data_dir: &Path, playing: bool, s: &Strings) {
    use app::relaunch::Loss;
    let loss = app::relaunch::note_loss(data_dir, playing, app::relaunch::now());
    match loss {
        Loss::Again => {
            tracing::error!("graphics: lost again right after a new start; not starting anew");
            crate::platform::android::notice(s.graphics_lost_again);
        }
        Loss::StartAnew if crate::platform::android::open_again_after_exit() => {}
        Loss::StartAnew | Loss::Unwritten => {
            crate::platform::android::notice(s.graphics_lost_body);
        }
    }
}

/// Whether this run has drawn nothing yet (Android: an event loop that ended before
/// the window was there, see `android_main`).
#[cfg(target_os = "android")]
pub fn nothing_drawn() -> bool {
    memory::frames() == 0
}

/// Of the system's list of how earlier runs ended (newest first, as `MainActivity`
/// writes it): the first three that ended badly. The newest crash the system kept a
/// record of is followed by the lines about it (the signal, where the thread was),
/// which begin with a tab in the list.
fn bad_exits(text: &str) -> Vec<&str> {
    const BAD: [&str; 4] = ["crash", "not answering", "signal", "low memory"];
    let mut lines = Vec::new();
    let (mut heads, mut detailed, mut taking) = (0, false, false);
    for line in text.lines() {
        if let Some(detail) = line.strip_prefix('\t') {
            if taking {
                detailed = true;
                lines.push(detail);
            }
            continue;
        }
        if heads == 3 {
            break;
        }
        taking = false;
        if BAD.iter().any(|word| line.contains(word)) {
            heads += 1;
            taking = !detailed;
            lines.push(line);
        }
    }
    lines
}

/// How long an iPhone's keyboard is kept away after the screen has begun to turn: the
/// turn takes about a third of a second, and a keyboard that comes up during it lies
/// the old way.
#[cfg(target_os = "ios")]
const KEYBOARD_AWAY_FOR_A_TURN: Duration = Duration::from_millis(600);

/// The side of the picture a phone keeps its glyphs in, at most (see `raw_input_hook`).
const PHONE_GLYPH_PICTURE_SIDE: usize = 4096;

/// The text of [`OneumApp::error_report`], from its parts. Of the log the last 80
/// lines that warn, report an error, tell of the graphics or the memory or begin a
/// run; of what the Java side wrote down the last 40 lines. Lines are cut at 600
/// characters and the whole at 60,000: a clipboard passes only so much between apps.
fn report_text(about: &[String], exits: &str, log: &str, java: &str, memory: &str) -> String {
    const WANTED: [&str; 6] = [
        " WARN ",
        " ERROR ",
        " memory: ",
        " graphics",
        "starting OnEum",
        "panic:",
    ];
    fn last(lines: Vec<&str>, count: usize) -> Vec<&str> {
        let from = lines.len().saturating_sub(count);
        lines[from..].to_vec()
    }
    let cut = |line: &str| line.chars().take(600).collect::<String>();
    let mut text = String::new();
    let mut part = |title: &str, lines: Vec<String>| {
        if lines.is_empty() {
            return;
        }
        text.push_str("--- ");
        text.push_str(title);
        text.push_str(" ---\n");
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
    };
    part("the app", about.to_vec());
    part("how earlier runs ended", exits.lines().map(cut).collect());
    let said = log
        .lines()
        .filter(|line| WANTED.iter().any(|word| line.contains(word)))
        .collect();
    part("the log", last(said, 80).into_iter().map(cut).collect());
    part(
        "crashes of the Java side",
        last(java.lines().collect(), 40)
            .into_iter()
            .map(cut)
            .collect(),
    );
    part("memory now", vec![memory.to_string()]);
    if text.chars().count() > 60_000 {
        text = text.chars().take(60_000).collect();
        text.push_str("\n(cut here)\n");
    }
    text
}

/// Of the app's log: what the runs before the last start wrote of their memory, the
/// last line of each of the two latest ("memory: …", see `memory`). A run that ended
/// for lack of memory says with it what had grown.
fn memory_of_earlier_runs(log: &str) -> Vec<&str> {
    let mut last_of_run: Vec<&str> = Vec::new();
    let mut current: Option<&str> = None;
    for line in log.lines() {
        if line.contains("starting OnEum") {
            last_of_run.extend(current.take());
        } else if line.contains(" memory: ") {
            current = Some(line);
        }
    }
    // (`current` is what this run wrote: not an earlier one.)
    let from = last_of_run.len().saturating_sub(2);
    last_of_run.split_off(from)
}

fn report_open_problems(app: &mut OneumApp, report: &OpenReport) {
    if report.recovered_corrupt_db.is_some() {
        app.alert = Some(Toast {
            text: match report.restored_from {
                Some(at) => app.lang.library_restored(&backups::made(at)),
                None => app.s().notice_db_recovered.into(),
            },
            warning: true,
            action: None,
            expires: None,
        });
    }
}

/// Pins `pin`, or unpins it if it is pinned. Only pins whose things still exist
/// (`live`) count toward the limit: the others are not shown and cannot be unpinned,
/// so they are dropped when room is needed rather than holding places.
fn toggle_pin(pinned: &mut Vec<Pin>, pin: Pin, live: impl Fn(&Pin) -> bool) {
    if let Some(at) = pinned.iter().position(|p| *p == pin) {
        pinned.remove(at);
        return;
    }
    let kept: Vec<Pin> = pinned.iter().filter(|p| live(p)).cloned().collect();
    if kept.len() < MAX_PINS {
        *pinned = kept;
        pinned.push(pin);
    }
}

/// Makes the pin of `from` one of `to` (a smart playlist renamed). If `to` was pinned
/// already, the first of the two stays where it is and the other goes.
fn repoint_pin(pinned: &mut Vec<Pin>, from: &Pin, to: Pin) {
    restate_pins(
        pinned,
        |pin| if pin == from { to.clone() } else { pin.clone() },
    );
}

/// Puts every pin as `restate` says it (an album by the key it is shown under now), and
/// keeps only the first of pins that have become the same.
fn restate_pins(pinned: &mut Vec<Pin>, restate: impl Fn(&Pin) -> Pin) {
    let mut seen: Vec<Pin> = Vec::new();
    pinned.retain_mut(|pin| {
        *pin = restate(pin);
        let first = !seen.contains(pin);
        if first {
            seen.push(pin.clone());
        }
        first
    });
}

/// Whether a correction profile named `name` can be kept among the listener's own
/// (`list`), where it takes the place of the one of its name and of `changed` (the
/// one it was made of by editing, if any): in the place of another always, as one
/// more only while there are fewer than [`app::settings::MAX_CORRECTIONS`].
fn correction_fits(list: &[crate::audio::PeqProfile], name: &str, changed: Option<&str>) -> bool {
    let others = list
        .iter()
        .filter(|p| p.name != name && Some(p.name.as_str()) != changed)
        .count();
    others < app::settings::MAX_CORRECTIONS
}

/// Keeps `profile` among the listener's own correction profiles (`list`), in the
/// place of the one of its name and of `changed` (see [`correction_fits`]). False
/// when there is no room for it: nothing is kept then, and nothing given up (the
/// listener is told, as for an equalizer preset or a smart playlist too many).
fn keep_correction(
    list: &mut Vec<crate::audio::PeqProfile>,
    profile: crate::audio::PeqProfile,
    changed: Option<&str>,
) -> bool {
    if !correction_fits(list, &profile.name, changed) {
        return false;
    }
    list.retain(|p| p.name != profile.name && Some(p.name.as_str()) != changed);
    list.push(profile);
    true
}

/// Whether the view `nav` is still there to go back to: a playlist while the library
/// has it, a smart playlist while there is one of its name.
fn still_there(
    nav: &Nav,
    smart: &[app::settings::SmartPlaylist],
    playlists: &[PlaylistInfo],
) -> bool {
    match nav {
        Nav::Smart(name) => smart.iter().any(|p| &p.name == name),
        Nav::Playlist(id) => playlists.iter().any(|p| p.id == *id),
        _ => true,
    }
}

/// The open view and the ones Back leads to, after an album became another one (`moved`:
/// its key before, and now). Where that makes two views in a row the same one (it was
/// opened from the other), Back does not lead from one to the other.
fn album_pages_follow(nav: &mut Nav, history: &mut Vec<Nav>, moved: (u64, u64)) {
    for page in history.iter_mut() {
        page.follow_album(moved);
    }
    nav.follow_album(moved);
    history.dedup();
    if history.last() == Some(nav) {
        history.pop();
    }
}

/// The view Back leads to: the last one of `history` that is still there. A playlist
/// deleted since (while an album reached from it was open), or a smart playlist
/// renamed or deleted since, is passed over and dropped: going back to it would show
/// an empty list under a name that is no longer there.
fn back_from(
    history: &mut Vec<Nav>,
    smart: &[app::settings::SmartPlaylist],
    playlists: &[PlaylistInfo],
) -> Option<Nav> {
    while let Some(previous) = history.pop() {
        if still_there(&previous, smart, playlists) {
            return Some(previous);
        }
    }
    None
}

/// Takes `items` out of the playlist `id` (on the edit thread), and says what the
/// window is to be told of it: nothing, when none of them is in the playlist.
fn remove_from_playlist(library: &Library, id: i64, items: &[i64]) -> Option<AppEvent> {
    // Removing is a single key press, so it must be undoable. What it is undone to
    // is read here, after the edits made before this one.
    let before = library.playlist_items(id);
    // Those of the items that are there to be taken out. None of them: they were
    // asked for before (Delete pressed again before the list had its answer), and
    // there is nothing to remove, to undo or to tell. Told again, the notice of the
    // removal that did happen gave way to one whose Undo put back what was there
    // anyway.
    // (Looked up in a set: every row of a long playlist taken out at a stroke was
    // otherwise compared with every row of it, on the thread all edits wait for.)
    let there: HashSet<i64> = before.iter().map(|item| item.item_id).collect();
    let removed: Vec<i64> = items
        .iter()
        .copied()
        .filter(|item| there.contains(item))
        .collect();
    if removed.is_empty() && library.playlists().iter().any(|list| list.id == id) {
        return None;
    }
    // (A playlist that is no more is told as before: the removal fails.)
    match library.remove_playlist_items(id, &removed) {
        Ok(()) if removed.is_empty() => None,
        Ok(()) => Some(AppEvent::RemovedFromPlaylist {
            id,
            before: before.into_iter().map(|item| item.track_id).collect(),
            removed,
        }),
        Err(error) => Some(AppEvent::EditFailed(error)),
    }
}

/// Turns a primary click with Control held into a secondary click (see
/// `raw_input_hook`).
fn control_click_is_secondary(events: &mut [egui::Event]) {
    for event in events {
        if let egui::Event::PointerButton {
            button, modifiers, ..
        } = event
            && *button == egui::PointerButton::Primary
            && modifiers.ctrl
            && !modifiers.mac_cmd
        {
            *button = egui::PointerButton::Secondary;
        }
    }
}

/// A pin as the library shows its thing now: an album by the key it is shown under,
/// an artist by the name it is shown under (the pin may hold another spelling: the
/// one the library showed when it was made, or the one of the page it was made on).
fn shown_pin(snapshot: &LibrarySnapshot, pin: &Pin) -> Pin {
    match pin {
        Pin::Album(key) => Pin::Album(snapshot.shown_album_key(*key)),
        Pin::Artist(name) => Pin::Artist(
            snapshot
                .artist_named(name)
                .map_or_else(|| name.clone(), |artist| artist.name.clone()),
        ),
        other => other.clone(),
    }
}

/// Where a pin leads.
fn pin_nav(pin: &Pin) -> Nav {
    match pin {
        Pin::Album(key) => Nav::Album(*key),
        Pin::Artist(name) => Nav::Artist(name.clone()),
        Pin::Genre(name) => Nav::Genre(name.clone()),
        Pin::Composer(name) => Nav::Composer(name.clone()),
        Pin::Playlist(id) => Nav::Playlist(*id),
        Pin::Smart(name) => Nav::Smart(name.clone()),
    }
}

/// The item of the queue that Song ▸ Play Selection goes to while the queue has the
/// keys: the first one that is `selected`, or without any the one that plays (`current`),
/// which is what the commands of that menu are for then.
fn queue_item_to_play(
    queue: &[QueueItem],
    selected: &HashSet<u64>,
    current: Option<u64>,
) -> Option<u64> {
    queue
        .iter()
        .map(|item| item.id)
        .find(|id| selected.contains(id))
        .or(current)
}

/// The panel at the right once `asked` is asked for while `now` is the one that is open:
/// asked for again, it is put away. Not from the mini player (`unseen`), where no panel
/// shows and it is asked for to be seen.
fn panel_after(now: RightPanel, asked: RightPanel, unseen: bool) -> RightPanel {
    if now == asked && !unseen {
        RightPanel::Hidden
    } else {
        asked
    }
}

/// "Pin to Sidebar" (or "Unpin") in a context menu.
fn pin_menu_item(
    ui: &mut egui::Ui,
    s: &Strings,
    pinned: &[Pin],
    pin: Pin,
    actions: &mut Vec<Action>,
) {
    let is_pinned = pinned.contains(&pin);
    let label = if is_pinned { s.unpin } else { s.pin_to_sidebar };
    let room = is_pinned || pinned.len() < MAX_PINS;
    if ui.add_enabled(room, egui::Button::new(label)).clicked() {
        actions.push(Action::TogglePin(pin));
        ui.close();
    }
}

pub(crate) fn next_repeat(mode: RepeatMode) -> RepeatMode {
    match mode {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    }
}

impl eframe::App for OneumApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        // The input of a pass that showed nothing comes again first: gone through then.
        let given_again = self
            .given_again
            .len(&raw.events, ctx.input(|input| input.time));
        // The on-screen keyboard of Android was put away by the user: the field that
        // was typed into lets go, so that a tap on it brings the keyboard back.
        #[cfg(target_os = "android")]
        if crate::platform::text_input::take_dismissed()
            && let Some(focused) = ctx.memory(|memory| memory.focused())
        {
            ctx.memory_mut(|memory| memory.surrender_focus(focused));
        }
        // The picture all glyphs are kept in is as wide as the largest texture the
        // device takes (8192 pixels here) and doubles its height when it is full, up
        // to a square: 256 MB, sent whole to the graphics device at every doubling.
        // A phone gets a quarter of that side; a full picture is started afresh.
        if crate::platform::PHONE
            && let Some(side) = raw.max_texture_side.as_mut()
        {
            *side = (*side).min(PHONE_GLYPH_PICTURE_SIDE);
        }
        if let Some(automation) = self.automation.as_mut() {
            automation.step(raw, given_again);
        }
        // A finger the system took away (the swipe to another app, a call) lets go of
        // what it held, as no tap (see `touch`). After the script's steps: a scripted
        // cancel is let go of as a real one.
        let max_click_dist = ctx.options(|options| options.input_options.max_click_dist);
        let said = self
            .touch_cancels
            .let_go(&mut raw.events, given_again, max_click_dist);
        self.touch_taken = said.taken;
        // What waits comes in the next pass (when the window shows something: while it
        // shows nothing, it would only be held again, pass after pass).
        if said.held && automation::shows_something(raw) {
            ctx.request_repaint();
        }
        // What the screen keeps for itself (status bar, home indicator), where the
        // system says so; see `platform::ios::scene`.
        // Whether the system is set to dark, where the window system does not tell.
        if let Some(dark) = window::system_is_dark() {
            raw.system_theme = Some(if dark {
                egui::Theme::Dark
            } else {
                egui::Theme::Light
            });
        }
        if let Some([top, left, bottom, right]) = window::safe_area_insets() {
            raw.safe_area_insets = Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                left,
                right,
                top,
                bottom,
            }));
        }
        // Control-click is a secondary click on a Mac; the window system delivers it as a
        // primary click with Control held. (Only there: on Windows, Ctrl+click is how
        // more than one row is selected.)
        if cfg!(target_os = "macos") {
            control_click_is_secondary(&mut raw.events);
        }
        // Edit-menu actions arrive through the responder chain (see platform::macos::responder).
        for action in responder::drain() {
            let key = |key, shift| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    shift,
                    command: true,
                    mac_cmd: true,
                    ..Default::default()
                },
            };
            raw.events.push(match action {
                EditAction::Cut => egui::Event::Cut,
                EditAction::Copy => egui::Event::Copy,
                EditAction::Paste => {
                    egui::Event::Paste(responder::pasteboard_text().unwrap_or_default())
                }
                EditAction::SelectAll => key(egui::Key::A, false),
                EditAction::Undo => key(egui::Key::Z, false),
                EditAction::Redo => key(egui::Key::Z, true),
            });
        }
        // A touch may change the field that is typed into (move its caret, empty it):
        // the on-screen keyboard of Android starts from nothing then.
        #[cfg(target_os = "android")]
        if raw.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::PointerButton { pressed: true, .. }
                    | egui::Event::Touch {
                        phase: egui::TouchPhase::Start,
                        ..
                    }
            )
        }) {
            crate::platform::text_input::reset();
        }
        // The keys of a keyboard on Android that are the app's (its shortcuts).
        #[cfg(target_os = "android")]
        raw.events.extend(
            crate::platform::text_input::drain_keys()
                .iter()
                .filter_map(hardkeys::event),
        );
        // What the on-screen keyboard of Android typed (see platform::android::text_input).
        #[cfg(target_os = "android")]
        raw.events.extend(
            crate::platform::text_input::drain()
                .into_iter()
                .flat_map(hardkeys::typed_events),
        );
        // The input as the hook leaves it: eframe gives it again when the pass shows
        // nothing (see `touch::GivenAgain`).
        self.given_again.remember(&raw.events, raw.time);
    }

    /// Runs for every pass, also while the window is hidden or fully covered (then
    /// without a UI pass): the close button, Finder opens and menu commands must not
    /// wait for the window to become visible again.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync(ctx);
        self.run_automation(ctx);
        // The frame before is waited for, so that what was made for it is given back
        // now and not when drawing pauses (see the function: a phone's driver).
        #[cfg(target_os = "android")]
        renderer::settle_finished_frames();
        // Asked last, right before this pass is drawn: a device that went while the
        // frame before was drawn (or was taken away by a verification step just now)
        // must not be drawn with again.
        if renderer::device_lost() {
            self.graphics_lost();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_started = Instant::now();
        if self.perf.first_frame_ms.is_none() {
            self.perf.first_frame_ms = Some(crate::app::process_uptime().as_secs_f64() * 1000.0);
        }
        let ctx = ui.ctx().clone();
        let (atlas, rows_used) = ctx.fonts(|fonts| {
            let [width, height] = fonts.font_image_size();
            // (Its fill is told as a share of the height it may grow to: its width.)
            let rows = fonts.font_atlas_fill_ratio() * width.max(height) as f32;
            ([width, height], rows as usize)
        });
        memory::note_frame(atlas, rows_used);
        // (While a message with something to say is up, the window stays as it is:
        // the mini player has no room for it, and would give way to it at once.)
        if !self.phone_mode
            && std::mem::take(&mut self.mini_toggle)
            && (self.mini.is_some() || self.alert.is_none())
        {
            self.toggle_mini(&ctx);
        }
        // The mini player shows the player bar and nothing else. What needs the whole
        // window (a question, Settings, the guide, the equalizer, a form, a message
        // with something to press) brings the whole window back: it would otherwise
        // be there unseen, and keys would go to it.
        if self.mini.is_some()
            && (self.dialog.is_some()
                || self.settings_open
                || self.eq_open
                || self.guide_open
                || self.form_open()
                || self.alert.is_some())
        {
            self.toggle_mini(&ctx);
        }
        // A correction that is being made on screen is heard while it is made. When
        // the place of its editor goes away (Settings is closed), so does what was
        // not saved of it: it would be heard on, with nothing on screen to say so.
        // (The ways out of that place ask first, and leave it open while the editor
        // is: `settings_may_close` on a desk, `Phone::go_back` on a phone.)
        let editor_there = match self.phone_mode {
            true => self.phone.holds_settings(),
            false => self.settings_open,
        };
        if std::mem::replace(&mut self.editor_was_there, editor_there) && !editor_there {
            self.peq_edit_cancel();
        }
        self.sync_frame(&ctx);
        self.global_shortcuts(&ctx);
        if self.phone_mode {
            if crate::platform::PHONE_KEYBOARD {
                self.menu_shortcuts(&ctx);
            }
            self.phone_frame(ui);
            // An iPhone that is turned while its keyboard is up: the system turns the
            // keyboards of its own text fields with the screen, but not the one of the
            // view the windowing library types into, which stays as it lay (on its
            // side, over the app). The field lets go of the keyboard while the screen
            // turns (no field is named for it) and takes it again once it has: it
            // comes back the right way round.
            #[cfg(target_os = "ios")]
            {
                let screen = ctx.viewport_rect();
                let wide = screen.width() > screen.height();
                if std::mem::replace(&mut self.screen_was_wide, wide) != wide && self.typing {
                    self.keyboard_away_until = Some(Instant::now() + KEYBOARD_AWAY_FOR_A_TURN);
                }
                match self.keyboard_away_until {
                    Some(until) if self.typing && Instant::now() < until => {
                        ctx.output_mut(|output| output.ime = None);
                        ctx.request_repaint_after(Duration::from_millis(50));
                    }
                    _ => self.keyboard_away_until = None,
                }
            }
        } else if self.mini.is_some() {
            // The mini player: the player bar is all there is.
            if crate::platform::MENU_IN_WINDOW {
                self.menu_shortcuts(&ctx);
            }
            self.player_bar(ui);
            egui::CentralPanel::default().show(ui, |_| {});
        } else {
            let mut actions: Vec<Action> = Vec::new();
            if crate::platform::MENU_IN_WINDOW {
                self.menu_shortcuts(&ctx);
            }
            if self.window_menu {
                self.menu_bar(ui);
            }
            self.top_bar(ui);
            self.player_bar(ui);
            self.meter_deck(ui);
            self.toast_bar(ui);
            self.sidebar(ui, &mut actions);
            self.right_panel(ui, &mut actions);
            egui::CentralPanel::default().show(ui, |ui| self.central(ui, &mut actions));

            self.drop_overlay(&ctx);
            self.drag_preview(&ctx);
            self.settings_window(&ctx);
            self.guide_window(&ctx);
            self.equalizer_window(&ctx);
            self.dialogs(&ctx);
            self.folder_form_window(&ctx);
            self.smart_editor_window(&ctx);
            self.relink_window(&ctx);
            self.duplicates_window(&ctx);
            self.correct_window(&ctx);
            for action in actions {
                self.apply(action);
            }
        }
        // The song that plays went on: what showed the one before follows it now.
        self.settle_playback_move(&ctx);

        // Keep the progress display moving while playing; otherwise draw only on demand.
        // (Not at all in the background: see `platform::lifecycle`.)
        if !crate::platform::lifecycle::in_foreground() {
            return;
        }
        if matches!(
            self.player.state,
            PlayState::Playing | PlayState::Loading | PlayState::Seeking
        ) {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if self.core.library.scan_status().running {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if let Some(expires) = self.toast.as_ref().and_then(|t| t.expires) {
            ctx.request_repaint_after(
                expires.saturating_duration_since(Instant::now()) + Duration::from_millis(50),
            );
        }
        self.window_follows_zoom(&ctx);
        self.track_window_size(&ctx);
        let frame_ms = frame_started.elapsed().as_secs_f64() * 1000.0;
        self.perf.last_frame_ms = frame_ms;
        self.perf.max_frame_ms = self.perf.max_frame_ms.max(frame_ms);
        self.perf.frames += 1;
    }

    fn on_exit(&mut self) {
        self.shutdown();
    }
}

impl Drop for OneumApp {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that was chosen on a phone and could not be read is told, whatever it
    /// was chosen for. (Only music that was brought in was: a playlist, a correction
    /// or a song that did not come went without a word.)
    #[test]
    fn a_chosen_file_that_cannot_be_read_is_told_for_every_purpose() {
        for purpose in [
            PickFor::Open,
            PickFor::Correction,
            PickFor::Room,
            PickFor::Playlist,
            PickFor::AppleLibrary,
            PickFor::ImportData,
        ] {
            assert!(purpose.tells_unread());
        }
        // These say it themselves, and more; and where the app writes to a place it
        // asked for, there is nothing to read.
        for purpose in [
            PickFor::ImportMusic,
            PickFor::MusicFolder,
            PickFor::ExportData,
            PickFor::ExportPlaylist(1),
            PickFor::SaveLog,
        ] {
            assert!(!purpose.tells_unread());
        }
    }

    #[test]
    fn the_report_to_copy_has_every_part_that_has_something() {
        let about = ["OnEum 0.1.0 (android)".to_string()];
        let exits =
            "Sun Nov 15 20:20:31  crash (native)  crash\n\tSIGABRT, on thread \"android_main\"\n";
        let log = "t1  INFO starting OnEum version=\"0.1.0\"\n\
                   t2  INFO library opened tracks=1500\n\
                   t3  INFO graphics: the window is drawn with this adapter\n\
                   t4  WARN a file could not be read\n\
                   t5  INFO memory: mappings=3000\n\
                   t6 ERROR graphics: the device is lost: Out of memory\n";
        let text = report_text(&about, exits, log, "", "mappings=3100");
        assert_eq!(
            text,
            "--- the app ---\n\
             OnEum 0.1.0 (android)\n\
             --- how earlier runs ended ---\n\
             Sun Nov 15 20:20:31  crash (native)  crash\n\
             \tSIGABRT, on thread \"android_main\"\n\
             --- the log ---\n\
             t1  INFO starting OnEum version=\"0.1.0\"\n\
             t3  INFO graphics: the window is drawn with this adapter\n\
             t4  WARN a file could not be read\n\
             t5  INFO memory: mappings=3000\n\
             t6 ERROR graphics: the device is lost: Out of memory\n\
             --- memory now ---\n\
             mappings=3100\n"
        );
        // Nothing went wrong yet: the app and its memory are still told.
        let text = report_text(&about, "", "t  INFO library opened\n", "", "mappings=1");
        assert_eq!(
            text,
            "--- the app ---\nOnEum 0.1.0 (android)\n--- memory now ---\nmappings=1\n"
        );
        // Of a long log the last lines, and a long line cut.
        let long: String = (0..200)
            .map(|n| format!("t{n} ERROR {}\n", "x".repeat(900)))
            .collect();
        let text = report_text(&about, "", &long, "", "m");
        assert!(
            !text.contains("t119 ERROR")
                && text.contains("t120 ERROR")
                && text.contains("t199 ERROR")
        );
        assert!(text.lines().all(|line| line.chars().count() <= 600));
        assert!(text.chars().count() <= 60_100);
    }

    #[test]
    fn the_memory_shown_is_what_earlier_runs_wrote_last() {
        let log = "\
t1  INFO starting OnEum version=\"0.1.0\"\n\
t2  INFO memory: mappings=3000 first run, early\n\
t3  INFO memory: mappings=60000 first run, late\n\
t4  INFO starting OnEum version=\"0.1.0\"\n\
t5  INFO starting OnEum version=\"0.1.0\"\n\
t6 ERROR memory: mappings=65000 third run\n\
t7  INFO starting OnEum version=\"0.1.0\"\n\
t8  INFO memory: mappings=3100 this run\n";
        assert_eq!(
            memory_of_earlier_runs(log),
            [
                "t3  INFO memory: mappings=60000 first run, late",
                "t6 ERROR memory: mappings=65000 third run",
            ]
        );
        assert!(memory_of_earlier_runs("t  INFO starting OnEum\nt  INFO memory: now\n").is_empty());
    }

    /// The list `MainActivity` writes of how earlier runs ended, as the About page of
    /// a phone shows it.
    #[test]
    fn the_exits_shown_are_the_bad_ones_and_the_newest_crash_has_its_details() {
        let list = "Sun Nov 15 19:10:01  exit 0\n\
                    Sun Nov 15 19:09:00  crash (native)  crash\n\
                    \tSIGSEGV (SEGV_MAPERR) at 0x10, on thread \"oneum\"\n\
                    \t#00 libgpu.so+0x1234 (draw+12)\n\
                    Sun Nov 15 18:35:29  ended by the user\n\
                    Sun Nov 15 18:35:09  crash (native)  crash\n\
                    \t#00 libother.so+0x10\n\
                    Sun Nov 15 18:00:58  not answering\n\
                    Sun Nov 15 17:00:00  low memory\n";
        assert_eq!(
            bad_exits(list),
            [
                "Sun Nov 15 19:09:00  crash (native)  crash",
                "SIGSEGV (SEGV_MAPERR) at 0x10, on thread \"oneum\"",
                "#00 libgpu.so+0x1234 (draw+12)",
                "Sun Nov 15 18:35:09  crash (native)  crash",
                "Sun Nov 15 18:00:58  not answering",
            ]
        );
        // A crash the system kept nothing of: the details of the next one are shown.
        let list = "a  crash (native)  crash\nb  crash (native)  crash\n\t#00 lib.so+0x1\n";
        assert_eq!(
            bad_exits(list),
            [
                "a  crash (native)  crash",
                "b  crash (native)  crash",
                "#00 lib.so+0x1"
            ]
        );
        assert!(bad_exits("x  exit 0\ny  ended by the user\n").is_empty());
    }

    /// The listener's own correction profiles are so many and no more: one more is
    /// refused, and none of those that are there is given up for it. (The oldest was
    /// once dropped for the thirty-first, without a word: bands set by hand that are
    /// in no file.) A profile that takes the place of another always fits.
    #[test]
    fn a_correction_profile_too_many_is_refused() {
        use crate::audio::PeqProfile;
        let most = app::settings::MAX_CORRECTIONS;
        let profile = |name: &str, preamp_db: f32| PeqProfile {
            name: name.into(),
            preamp_db,
            filters: Vec::new(),
        };
        let names =
            |list: &[PeqProfile]| -> Vec<String> { list.iter().map(|p| p.name.clone()).collect() };
        let mut list: Vec<PeqProfile> = Vec::new();
        for n in 0..most {
            assert!(keep_correction(
                &mut list,
                profile(&format!("p{n}"), 0.0),
                None
            ));
        }
        let full = names(&list);
        assert_eq!(full.len(), most);
        // One more: refused, and all that were there are there.
        assert!(!correction_fits(&list, "one more", None));
        assert!(!keep_correction(&mut list, profile("one more", 0.0), None));
        assert_eq!(names(&list), full);
        // Under the name of one that is there (imported again, saved under it): its
        // values are the new ones.
        assert!(keep_correction(&mut list, profile("p3", -4.0), None));
        assert_eq!(list.len(), most);
        assert_eq!(
            list.iter().find(|p| p.name == "p3").map(|p| p.preamp_db),
            Some(-4.0)
        );
        assert!(names(&list).contains(&"p0".to_string()));
        // One that was changed, kept under another name: it takes its own place.
        assert!(correction_fits(&list, "p5 again", Some("p5")));
        assert!(keep_correction(
            &mut list,
            profile("p5 again", 0.0),
            Some("p5")
        ));
        assert_eq!(list.len(), most);
        assert!(!names(&list).contains(&"p5".to_string()));
        // With room for one, one more fits.
        list.pop();
        assert!(keep_correction(&mut list, profile("the last", 0.0), None));
        assert_eq!(list.len(), most);
        // What the listener is told names the number.
        for s in [&crate::i18n::KO, &crate::i18n::EN] {
            assert!(s.correction_full.contains(&most.to_string()));
        }
    }

    /// Back passes over what is no longer there: a playlist that was deleted while
    /// an album reached from it was open, like a smart playlist that was renamed or
    /// deleted. (It led into the deleted playlist: an empty list without a name.)
    #[test]
    fn back_passes_over_what_is_gone() {
        let smart = |name: &str| app::settings::SmartPlaylist {
            name: name.into(),
            query: "rating:5".into(),
        };
        let playlist = |id: i64| PlaylistInfo {
            id,
            name: format!("List {id}"),
            item_count: 0,
        };
        let (smarts, playlists) = ([smart("Loved")], [playlist(5)]);
        // Songs, then a playlist, an album from it, the album's artist.
        let visited = || vec![Nav::Songs, Nav::Playlist(5), Nav::Album(7)];
        let mut history = visited();
        assert_eq!(
            back_from(&mut history, &smarts, &playlists),
            Some(Nav::Album(7))
        );
        assert_eq!(
            back_from(&mut history, &smarts, &playlists),
            Some(Nav::Playlist(5))
        );
        assert_eq!(history, [Nav::Songs]);
        // The playlist was deleted meanwhile: Back from the album leads past it.
        let mut history = vec![Nav::Songs, Nav::Playlist(5)];
        assert_eq!(back_from(&mut history, &smarts, &[]), Some(Nav::Songs));
        assert!(history.is_empty());
        // So for a smart playlist that is gone; one that is there is gone back to.
        let mut history = vec![
            Nav::Smart("Loved".into()),
            Nav::Smart("Gone".into()),
            Nav::Playlist(6),
        ];
        assert_eq!(
            back_from(&mut history, &smarts, &playlists),
            Some(Nav::Smart("Loved".into()))
        );
        // Nothing left to go back to.
        let mut history = vec![Nav::Playlist(6)];
        assert_eq!(back_from(&mut history, &smarts, &playlists), None);
        assert!(history.is_empty());
    }

    /// An album that became another one (a scan found new tags) keeps its place among
    /// the views: the view it was opened from is still where Back leads. (Its page was
    /// opened anew: Back led to the page of the album that is gone, and from there to
    /// all albums.)
    #[test]
    fn the_page_of_an_album_that_is_another_now_stays_where_it_is() {
        let artist = || Nav::Artist("Band".into());
        let mut nav = Nav::Album(1);
        let mut history = vec![Nav::Artists, artist()];
        album_pages_follow(&mut nav, &mut history, (1, 2));
        assert_eq!(nav, Nav::Album(2));
        assert_eq!(history, [Nav::Artists, artist()]);
        // Under another view, and where nothing of it is open.
        let mut nav = artist();
        let mut history = vec![Nav::Albums, Nav::Album(2)];
        album_pages_follow(&mut nav, &mut history, (2, 3));
        assert_eq!(
            (&nav, &history[..]),
            (&artist(), &[Nav::Albums, Nav::Album(3)][..])
        );
        album_pages_follow(&mut nav, &mut history, (7, 8));
        assert_eq!(
            (&nav, &history[..]),
            (&artist(), &[Nav::Albums, Nav::Album(3)][..])
        );
        // Two albums that are one now: Back does not lead from it to itself.
        let mut nav = Nav::Album(4);
        let mut history = vec![artist(), Nav::Album(3), Nav::Album(5)];
        album_pages_follow(&mut nav, &mut history, (5, 3));
        assert_eq!(
            (&nav, &history[..]),
            (&Nav::Album(4), &[artist(), Nav::Album(3)][..])
        );
        album_pages_follow(&mut nav, &mut history, (4, 3));
        assert_eq!((&nav, &history[..]), (&Nav::Album(3), &[artist()][..]));
    }

    /// A linked folder that was moved is followed to its new place; one the library does
    /// not know under its old place is at least read where it is.
    #[test]
    fn a_moved_folder_is_followed_or_added_where_it_is() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::library::LibraryPaths {
            data_dir: temp.path().join("data"),
            cache_dir: temp.path().join("cache"),
        };
        let library = Library::open(paths).unwrap().0;
        let folder = |name: &str| {
            let folder = temp.path().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            folder
        };
        let (was, unknown) = (folder("Music"), temp.path().join("Unknown"));
        library.add_folder(&was).unwrap();
        let (now, other) = (temp.path().join("Records"), folder("Other"));
        std::fs::rename(&was, &now).unwrap();
        follow_folders(&library, &[(was, now.clone()), (unknown, other.clone())]);
        let roots: Vec<PathBuf> = library.roots().into_iter().map(|root| root.path).collect();
        assert_eq!(roots, [now, other]);
    }

    /// While a question or a form is open over the window, a command of the menus (or
    /// its shortcut) that is about the window is not carried out: it opens nothing
    /// over the question and changes nothing behind it. ("New Smart Playlist" once
    /// opened its form over "Delete this playlist?", and Return typed into the form's
    /// name answered the question under it; "New Playlist" replaced a name that was
    /// being typed; the mini player threw the question away.) What acts on songs or
    /// on the volume is carried out as ever. With nothing open, everything is.
    #[test]
    fn a_command_for_the_window_is_not_carried_out_over_a_question() {
        use UiRequest as R;
        let for_the_window = [
            R::Settings,
            R::OpenFiles,
            R::AddFolder,
            R::NewPlaylist,
            R::NewSmartPlaylist,
            R::RelinkMissing,
            R::Duplicates,
            R::ImportPlaylist,
            R::Find,
            R::GoToCurrent,
            R::ToggleQueue,
            R::ToggleInfo,
            R::ToggleMeter,
            R::MiniPlayer,
            R::Equalizer,
            R::UserGuide,
            R::PlaylistRename,
            R::PlaylistExport,
            R::PlaylistDelete,
            R::SongInfo,
            R::SongCorrect,
        ];
        let for_songs = [
            R::ToggleMute,
            R::SongPlay,
            R::SongPlayNext,
            R::SongPlaySimilar,
            R::SongAddToQueue,
            R::SongToggleFavorite,
            R::SongShowInFinder,
        ];
        for request in for_the_window {
            assert!(request.needs_window(), "{request:?}");
            assert!(request.goes_ahead(false), "{request:?} with nothing open");
            assert!(!request.goes_ahead(true), "{request:?} over a question");
        }
        for request in for_songs {
            assert!(!request.needs_window(), "{request:?}");
            assert!(request.goes_ahead(false), "{request:?} with nothing open");
            assert!(request.goes_ahead(true), "{request:?} over a question");
        }
    }

    /// Song ▸ Play Selection, while the queue has the keys, goes to the song in the
    /// queue as Return does there. (It played the selected songs as those of a list:
    /// they took the place of the whole queue.)
    #[test]
    fn a_song_of_the_queue_is_played_where_it_is_in_it() {
        let queue: Vec<QueueItem> = [(1, 100), (2, 200), (3, 100)]
            .map(|(id, track)| QueueItem { id, track })
            .into();
        let play = |selected: &[u64], current: Option<u64>| {
            queue_item_to_play(&queue, &selected.iter().copied().collect(), current)
        };
        assert_eq!(play(&[2], Some(1)), Some(2));
        // (The second copy of a song, not the first.)
        assert_eq!(play(&[3], Some(1)), Some(3));
        assert_eq!(play(&[3, 2], Some(1)), Some(2), "from the first of several");
        assert_eq!(play(&[], Some(1)), Some(1), "with none, the one that plays");
        assert_eq!(play(&[9], Some(1)), Some(1), "one that has left the queue");
        assert_eq!(play(&[], None), None);
    }

    /// A panel asked for again is put away; from the mini player, where no panel is to
    /// be seen, it is there to be seen once the whole window is back.
    #[test]
    fn a_panel_asked_for_from_the_mini_player_is_shown() {
        use RightPanel::{Hidden, Info, Queue};
        assert_eq!(panel_after(Hidden, Queue, false), Queue);
        assert_eq!(panel_after(Info, Queue, false), Queue);
        assert_eq!(panel_after(Queue, Queue, false), Hidden);
        assert_eq!(panel_after(Hidden, Queue, true), Queue);
        assert_eq!(panel_after(Queue, Queue, true), Queue);
    }

    /// A library in a temporary folder with three songs, and their ids.
    fn library_of_three() -> (tempfile::TempDir, Arc<Library>, Vec<TrackId>) {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        std::fs::create_dir_all(&music).unwrap();
        for name in ["one", "two", "three"] {
            // A quarter of a second of silence: 16 bits, one channel, 8 kHz.
            let data = [0u8; 4000];
            let mut wav = Vec::new();
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&8000u32.to_le_bytes());
            wav.extend_from_slice(&16000u32.to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
            wav.extend_from_slice(&data);
            std::fs::write(music.join(format!("{name}.wav")), wav).unwrap();
        }
        let (library, _) = Library::open(crate::library::LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .unwrap();
        library.add_folder(&music).unwrap();
        assert!(library.wait_for_scan(Duration::from_secs(30)));
        let ids: Vec<TrackId> = library.snapshot().tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), 3);
        (dir, library, ids)
    }

    /// "Remove from playlist" asked twice of the same rows (Delete pressed again
    /// before the list had the first answer) removes them once, and says so once:
    /// the second time nothing is removed, and nothing is told. (It once told of a
    /// removal again, with an Undo that put back the list as it was after the first:
    /// the Undo of the first was gone, and so was what had been selected meanwhile.)
    #[test]
    fn removing_from_a_playlist_twice_is_told_once() {
        let (_dir, library, ids) = library_of_three();
        let playlist = library.create_playlist_with("Drive", &ids).unwrap();
        let items = library.playlist_items(playlist);
        let second = items[1].item_id;
        match remove_from_playlist(&library, playlist, &[second]) {
            Some(AppEvent::RemovedFromPlaylist {
                id,
                before,
                removed,
            }) => {
                assert_eq!(id, playlist);
                assert_eq!(before, ids, "what Undo puts back: all three");
                assert_eq!(removed, [second], "the rows that are no longer selected");
            }
            _ => panic!("the removal is told, with what to undo it to"),
        }
        let left: Vec<TrackId> = library
            .playlist_items(playlist)
            .iter()
            .map(|item| item.track_id)
            .collect();
        assert_eq!(left, [ids[0], ids[2]]);
        // The same again: there is nothing to remove, and nothing to tell.
        assert!(remove_from_playlist(&library, playlist, &[second]).is_none());
        // With one that is still there: that one goes, and is the one told of.
        let first = items[0].item_id;
        match remove_from_playlist(&library, playlist, &[second, first]) {
            Some(AppEvent::RemovedFromPlaylist {
                before, removed, ..
            }) => {
                assert_eq!(before, [ids[0], ids[2]]);
                assert_eq!(removed, [first]);
            }
            _ => panic!("the removal is told"),
        }
        // A playlist that is no more is still an error that is told.
        library.delete_playlist(playlist).unwrap();
        assert!(matches!(
            remove_from_playlist(&library, playlist, &[items[0].item_id]),
            Some(AppEvent::EditFailed(LibraryError::NotFound))
        ));
    }

    /// Pins of things that are gone (a deleted playlist) do not hold places: when the
    /// visible pins leave room, a new pin takes it and the gone ones are dropped.
    #[test]
    fn pins_of_gone_things_make_room() {
        let mut pinned: Vec<Pin> = (0..MAX_PINS as i64).map(Pin::Playlist).collect();
        // All twelve exist: no room.
        toggle_pin(&mut pinned, Pin::Genre("Jazz".into()), |_| true);
        assert_eq!(pinned.len(), MAX_PINS);
        assert!(!pinned.contains(&Pin::Genre("Jazz".into())));
        // Playlists 0 and 1 were deleted: room, and they go.
        let gone = [Pin::Playlist(0), Pin::Playlist(1)];
        toggle_pin(&mut pinned, Pin::Genre("Jazz".into()), |p| {
            !gone.contains(p)
        });
        assert_eq!(pinned.len(), MAX_PINS - 1);
        assert!(pinned.contains(&Pin::Genre("Jazz".into())));
        assert!(!pinned.iter().any(|p| gone.contains(p)));
        // Toggling a pinned thing unpins it.
        toggle_pin(&mut pinned, Pin::Genre("Jazz".into()), |_| true);
        assert!(!pinned.contains(&Pin::Genre("Jazz".into())));
    }

    /// On a Mac a click with Control held is a secondary click; with Command held (or
    /// with nothing) it stays what it is. (The conversion is applied on macOS only: on
    /// Windows, Ctrl+click selects.)
    #[test]
    fn a_control_click_becomes_a_secondary_click() {
        let click = |ctrl: bool, mac_cmd: bool| egui::Event::PointerButton {
            pos: egui::pos2(10.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers {
                ctrl,
                mac_cmd,
                ..Default::default()
            },
        };
        let mut events = vec![click(true, false), click(false, true), click(false, false)];
        control_click_is_secondary(&mut events);
        let buttons: Vec<egui::PointerButton> = events
            .iter()
            .filter_map(|event| match event {
                egui::Event::PointerButton { button, .. } => Some(*button),
                _ => None,
            })
            .collect();
        assert_eq!(
            buttons,
            [
                egui::PointerButton::Secondary,
                egui::PointerButton::Primary,
                egui::PointerButton::Primary
            ]
        );
    }

    /// A smart playlist renamed to the name of another pinned one: one pin for it, at
    /// the first of the two places.
    #[test]
    fn a_renamed_smart_playlist_is_pinned_once() {
        let smart = |name: &str| Pin::Smart(name.into());
        let mut pinned = vec![smart("B"), Pin::Album(7), smart("A")];
        repoint_pin(&mut pinned, &smart("A"), smart("B"));
        assert_eq!(pinned, [smart("B"), Pin::Album(7)]);
        let mut pinned = vec![Pin::Album(7), smart("A"), Pin::Playlist(1)];
        repoint_pin(&mut pinned, &smart("A"), smart("C"));
        assert_eq!(pinned, [Pin::Album(7), smart("C"), Pin::Playlist(1)]);
    }

    /// An album pinned under a key that has since become an alias (its tracks merged
    /// into another album) is the same pin as that album's.
    #[test]
    fn an_album_pinned_before_a_merge_is_pinned_once() {
        use crate::library::album_key;
        use crate::model::test_track;
        let folder = "/music/Sessions";
        let mut tagged = test_track(1);
        tagged.path = std::path::PathBuf::from(format!("{folder}/01.flac"));
        tagged.album = "Sessions".into();
        tagged.album_artist = "Band".into();
        tagged.album_key = album_key("Sessions", "Band", false, &tagged.path);
        let mut untagged = test_track(2);
        untagged.path = std::path::PathBuf::from(format!("{folder}/02.flac"));
        untagged.album = "Sessions".into();
        untagged.album_key = album_key("Sessions", "", false, &untagged.path);
        let (alias, shown) = (untagged.album_key, tagged.album_key);
        let snapshot = LibrarySnapshot::from_tracks(vec![tagged, untagged]);
        assert_eq!(snapshot.shown_album_key(alias), shown);

        let mut pinned = vec![Pin::Album(alias), Pin::Playlist(1), Pin::Album(shown)];
        restate_pins(&mut pinned, |pin| shown_pin(&snapshot, pin));
        assert_eq!(pinned, [Pin::Album(shown), Pin::Playlist(1)]);
        // Toggling the album as its menu offers it unpins it.
        toggle_pin(
            &mut pinned,
            shown_pin(&snapshot, &Pin::Album(shown)),
            |_| true,
        );
        assert_eq!(pinned, [Pin::Playlist(1)]);
    }

    /// A press that goes on acts on what is on screen as an open menu does: while the
    /// pointer is down on a control (the stars of Song Info, say), what shows the song
    /// that played is not moved on to the next one under it, and the click is given to
    /// the song it was made on. Once the press is over, and when it was made on nothing
    /// that can be pressed, nothing waits.
    #[test]
    fn a_press_on_a_control_is_acted_on_until_it_is_let_go() {
        let ctx = egui::Context::default();
        let at = std::cell::Cell::new(egui::Pos2::ZERO);
        let clicks = std::cell::Cell::new(0);
        let frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let button = ui.button("stars");
                at.set(button.rect.center());
                clicks.set(clicks.get() + usize::from(button.clicked()));
            });
            output.textures_delta.clear();
            acted_on(&ctx)
        };
        let button = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(!frame(Vec::new()));
        let on = at.get();
        assert!(
            !frame(vec![egui::Event::PointerMoved(on)]),
            "only pointed at"
        );
        assert!(frame(vec![button(on, true)]), "pressed");
        assert!(frame(Vec::new()), "held");
        assert!(!frame(vec![button(on, false)]), "let go: the click is made");
        assert_eq!(clicks.get(), 1);
        // A press beside every control holds nothing.
        let beside = on + egui::vec2(0.0, 200.0);
        assert!(!frame(vec![
            egui::Event::PointerMoved(beside),
            button(beside, true)
        ]));
        assert!(!frame(vec![button(beside, false)]));
    }

    /// What showed the song that played when it changed is what moves on with it, and
    /// only while it still does: Song Info asked for, or a row chosen, after the change
    /// (in a menu opened before it, say) stays as chosen.
    #[test]
    fn what_was_chosen_after_the_song_changed_stays() {
        let (a, b, c, x): (TrackId, TrackId, TrackId, TrackId) = (1, 2, 3, 9);
        let one = |key: TrackId| HashSet::from([key as u64]);
        let views = [
            (Nav::Songs, one(a)),
            (Nav::Favorites, one(x)),
            (Nav::Playlist(5), HashSet::from([70])),
            (Nav::Album(4), HashSet::from([a as u64, x as u64])),
            (Nav::Albums, one(a)),
        ];
        let selections = || views.iter().map(|(nav, selection)| (nav, selection));
        // Song Info was shut, and asked for the song that played after it ended (from
        // the menu of its row): it shows that song, as asked.
        let moved = PlaybackMove::new(a, b, 1, None, false, selections(), false);
        assert_eq!(moved.info_after(Some(a)), Some(a));
        assert_eq!(moved.info_after(None), None);
        // Song Info showed the song that played when it changed: it moves on, unless
        // another song was asked for since, or the same one was asked for again (from
        // the menu bar, whose menu was open when the song changed).
        let mut moved = PlaybackMove::new(a, b, 1, Some(a), false, selections(), false);
        assert_eq!(moved.info_after(Some(a)), Some(b));
        assert_eq!(moved.info_after(Some(x)), Some(x));
        let mut asked_again = moved.clone();
        asked_again.chose_info();
        assert_eq!(asked_again.info_after(Some(a)), Some(a));
        // The lists that move: one row selected, of the song that played (a playlist's
        // rows are its items: told when the move is made). Not another song's, not two
        // rows, not a list of albums: those lists are not even rebuilt.
        let navs: Vec<(Nav, u64)> = moved.lists.iter().map(|s| (s.nav.clone(), s.key)).collect();
        assert_eq!(navs, [(Nav::Songs, a as u64), (Nav::Playlist(5), 70)]);
        // Still that row: it moves. Another row chosen since, or one more: it stays.
        let songs = &moved.lists[0];
        assert!(PlaybackMove::still_selected(songs, &one(a)));
        assert!(!PlaybackMove::still_selected(songs, &one(x)));
        assert!(!PlaybackMove::still_selected(
            songs,
            &HashSet::from([a as u64, x as u64])
        ));
        // A row of the list chosen anew since (the same one, too): that list stays.
        moved.chose_in(&Nav::Songs);
        assert!(moved.lists.iter().all(|shown| shown.nav != Nav::Songs));
        // The song went on again before the move was made: what showed the first one
        // moves on to the last, and so does what showed the one in between when it
        // gave way (the queue's steps counted from there).
        let first = PlaybackMove::new(a, b, 1, None, false, selections(), false);
        let between = [(Nav::Favorites, one(b))];
        let more = PlaybackMove::new(
            b,
            c,
            1,
            Some(b),
            false,
            between.iter().map(|(nav, selection)| (nav, selection)),
            false,
        );
        let later = first.then(more);
        assert_eq!((later.from, later.to, later.step), (a, c, 2));
        assert_eq!(later.info_after(Some(b)), Some(c));
        let favorites = later
            .lists
            .iter()
            .find(|s| s.nav == Nav::Favorites)
            .unwrap();
        assert_eq!(
            (favorites.song, favorites.key, later.step - favorites.before),
            (b, b as u64, 1)
        );
        // A phone's lists are not followed (songs are chosen there to act on them).
        let phone = PlaybackMove::new(a, b, 1, None, true, selections(), true);
        assert!(phone.lists.is_empty());
        assert_eq!(phone.sheet, Some(a));
    }
}
