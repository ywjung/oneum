//! The phone screens: one narrow screen that is touched.
//!
//! The same app as on a desk (the same library and player snapshots, the same actions),
//! laid out for a phone: tabs at the bottom, a stack of pages in each, the player as a
//! bar above the tabs that opens to the full screen, and sheets from below for what a
//! right-click offers on a desk. Rows are tall enough to hit with a finger, and nothing
//! depends on a pointer hovering or on a keyboard (where a phone passes on the keys of
//! one, the shortcuts of the menus work: [`OneumApp::phone_request`]).
//!
//! The module is compiled everywhere: `ONEUM_PHONE=1` shows these screens in a window on
//! a Mac, which is how they are worked on and checked without a phone.
use super::dialogs::Dialog;
use super::icons::{self, Icon};
use super::lists::{self, Rediscover};
use super::{
    Action, NameKind, Nav, OneumApp, Row, ToastAction, UiRequest, meter, next_repeat, spectrum,
    theme, widgets,
};
use crate::app::settings::{MAX_PINS, Pin};
use crate::i18n::format_time;
use crate::model::{Track, TrackId};
use crate::playback::{Command, PlayState, RepeatMode};
use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Layout, Rect, RichText, Sense, Ui, UiBuilder,
    pos2, vec2,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod edit;
mod info;

/// Height of the bar at the top of a page: where one is and the way back.
const HEADER: f32 = 50.0;
/// Height of the tab bar, above the home indicator.
const TAB_BAR: f32 = 54.0;
/// Height of the bar of the playing song above the tabs.
const MINI: f32 = 62.0;
/// A row with a cover and two lines of text.
const ROW: f32 = 62.0;
/// A row with one line of text and an icon.
const MENU_ROW: f32 = 54.0;
/// Space kept free at the sides of a page.
const SIDE: f32 = 16.0;
/// The smallest thing a finger is asked to hit.
const TOUCH: f32 = 44.0;
/// The least size of the buttons that lie side by side in the search field, each of
/// which does another thing to what was typed (keep it, throw it away): what the
/// systems ask of a touch target, 44 points on an iPhone and 48 dp on Android.
const FIELD_BUTTON: f32 = if cfg!(target_os = "android") {
    48.0
} else {
    TOUCH
};
/// The least width the full player's controls need beside the cover (five buttons of
/// the transport, each to be hit by a finger).
const CONTROLS_MIN_WIDTH: f32 = 260.0;
/// Below this a cover in the full player is no cover any more.
const COVER_MIN_SIDE: f32 = 72.0;
/// Below this the words of a song and the meters, which stand in the place of the
/// cover, cannot be read there.
const VIEW_MIN_SIDE: f32 = 160.0;
/// What the words or the meters are left of a low window at the least: below it the
/// buttons under them go too.
const VIEW_MIN_HEIGHT: f32 = 110.0;
/// Height of the full player's controls below the cover: the song, the seek bar, the
/// buttons, the volume.
const CONTROLS: f32 = 292.0;
/// Height of the row of the buttons among them (shuffle, previous, play, next, repeat).
const TRANSPORT: f32 = 76.0;

/// What shows behind a button of the search field that the pointer is over or that
/// has the keyboard, as the icon buttons show it (`widgets::icon_button`).
fn field_button_ground(ui: &Ui, rect: Rect, response: &egui::Response) {
    let visuals = ui.visuals();
    if response.hovered() || response.has_focus() {
        ui.painter()
            .rect_filled(rect, 6.0, visuals.widgets.hovered.weak_bg_fill);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            6.0,
            visuals.selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
}

fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Library,
    Search,
    Playlists,
    Settings,
}

const TABS: [Tab; 4] = [Tab::Library, Tab::Search, Tab::Playlists, Tab::Settings];

/// A page above the first one of a tab.
#[derive(Debug, Clone, PartialEq)]
enum Page {
    /// A view of the library, as on a desk.
    List(Nav),
    Settings(SettingsPage),
}

/// The page on which a correction is made on screen: its editor is part of the
/// playback settings.
const EDITOR_PAGE: Page = Page::Settings(SettingsPage::Playback);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    Library,
    Playback,
    Equalizer,
    General,
    /// The keys of a keyboard, where the phone passes them on.
    Shortcuts,
    Guide,
    About,
}

/// What the search looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
enum SearchKind {
    #[default]
    Songs,
    Albums,
    Artists,
}

/// What a sheet that came up from below is about.
#[derive(Debug, Clone, PartialEq)]
enum Sheet {
    /// A song: in a playlist (playlist, item) or in the queue (item), if it was
    /// reached there. `lines` is what the sheet offers, decided when it comes up (see
    /// [`song_lines`]).
    Track {
        track: TrackId,
        playlist: Option<(i64, i64)>,
        queue_item: Option<u64>,
        lines: Vec<SongLine>,
    },
    /// Which playlist to add these songs to.
    AddToPlaylist(Vec<TrackId>),
    Album(u64),
    Playlist(i64),
    Smart(String),
    /// The sleep timer's choices.
    Sleep,
    /// The stars of these songs.
    Rating(Vec<TrackId>),
    Info(TrackId),
    Artist(String),
    Name(NameKind, String),
    /// The orders the songs of this list can be put in.
    Sort(Nav),
    /// What can be done with the songs chosen in this list.
    Selection(Nav),
    /// What can be done with the entries chosen in the queue.
    QueueSelection,
}

impl Sheet {
    /// See [`Phone::follow_album`].
    fn follow_album(&mut self, moved: (u64, u64)) {
        match self {
            Self::Album(key) if *key == moved.0 => *key = moved.1,
            Self::Sort(nav) | Self::Selection(nav) => nav.follow_album(moved),
            _ => {}
        }
    }
}

/// A line of the sheet of a song.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SongLine {
    Relink,
    PlayNext,
    Enqueue,
    PlaySimilar,
    AddToPlaylist,
    Rating,
    Favorite,
    GoToAlbum,
    GoToArtist,
    Info,
    ShowInFolder,
    ShowInSongs,
    StopAfter,
    Section,
    Sleep,
    RemoveFromQueue,
    RemoveFromPlaylist,
    RemoveFromLibrary,
}

/// What is known of a song when its sheet comes up, as far as it decides which lines
/// the sheet has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SongFacts {
    /// Its file is gone.
    missing: bool,
    /// It is a song of a media server or of a network folder, not one of the library.
    remote: bool,
    /// The library has a page of its artist.
    artist: bool,
    /// It is the song that plays.
    playing: bool,
    /// It was reached in the queue.
    in_queue: bool,
    /// It was reached in a playlist.
    in_playlist: bool,
    /// The phone has a file manager that can be asked to show a folder.
    file_manager: bool,
}

/// The lines of the sheet of a song, from its top.
///
/// They are decided once, when the sheet comes up, and kept with it. Which lines there
/// are depends on things that change while the sheet is up: the song that plays ends
/// and another begins (four lines are for the playing song only), a scan finds a file
/// again. Decided anew in every frame, the lines below such a line moved to another
/// place the moment it came or went: "Remove from Queue" to where "Show in Songs" had
/// been, under a finger on its way down. A line whose ground is gone stays where it
/// is, and answers nothing (see [`song_sheet_lines`]).
fn song_lines(facts: SongFacts) -> Vec<SongLine> {
    let mut lines = Vec::with_capacity(16);
    // A song whose file is gone: first, the way to link it to a file.
    if facts.missing {
        lines.push(SongLine::Relink);
    }
    lines.extend([SongLine::PlayNext, SongLine::Enqueue]);
    // A song of a media server is played, and that is all: it is not in the library,
    // so it goes into no playlist, has no stars and no heart, is in no album of the
    // library nor in a folder of the phone, and cannot be taken out of the library.
    // The lines for those are not in its sheet: each could only be answered with
    // "not for songs of the network" (its info shows no stars to give either).
    if !facts.remote {
        lines.extend([
            // (What goes with it is looked for in the library: see above.)
            SongLine::PlaySimilar,
            SongLine::AddToPlaylist,
            // The stars it has, and the way to give it others.
            SongLine::Rating,
            SongLine::Favorite,
            SongLine::GoToAlbum,
        ]);
    }
    if facts.artist {
        lines.push(SongLine::GoToArtist);
    }
    lines.push(SongLine::Info);
    // The folder the file is in, in the phone's file manager.
    if facts.file_manager && !facts.remote {
        lines.push(SongLine::ShowInFolder);
    }
    if facts.playing {
        // Where it is among all songs (on a desk: a click on its title). A song of a
        // media server is not among them.
        if !facts.remote {
            lines.push(SongLine::ShowInSongs);
        }
        lines.extend([
            SongLine::StopAfter,
            // A section of the song to play over and over: where it begins, where it
            // ends, and off again, one step at each choice.
            SongLine::Section,
            SongLine::Sleep,
        ]);
    }
    // What takes the song away comes last: out of where it was reached. (A song of
    // a media server that was reached in the player is in nothing it could be taken
    // out of here.)
    if facts.in_queue {
        lines.push(SongLine::RemoveFromQueue);
    } else if facts.in_playlist {
        lines.push(SongLine::RemoveFromPlaylist);
    } else if !facts.remote {
        lines.push(SongLine::RemoveFromLibrary);
    }
    lines
}

/// What the lines of a song's sheet say and answer to now: what can change while the
/// sheet is up without a line coming or going.
#[derive(Debug, Clone, Copy)]
struct SongNow {
    /// The stars the song has, in words.
    rating: &'static str,
    favorite: bool,
    /// The song is the one that plays: the lines about the playing song are about it.
    playing: bool,
    /// Its file is (still) gone.
    missing: bool,
    /// The library (still) has a page of its artist.
    artist: bool,
    /// Playing stops after the song that plays.
    stop_after: bool,
    /// What the next step of marking a section to repeat is called, and whether one
    /// is being repeated (the step ends it).
    section: &'static str,
    repeating: bool,
}

/// Draws the lines of a song's sheet, each in its place, and says which one was
/// tapped. A line whose ground is gone since the sheet came up (the song is no longer
/// the one that plays, its file was found) is shown dimmed and answers nothing: it
/// keeps its place, so that no other line comes under the finger.
fn song_sheet_lines(
    ui: &mut Ui,
    s: &crate::i18n::Strings,
    lines: &[SongLine],
    now: &SongNow,
) -> Option<SongLine> {
    use Look::{Plain, Warning};
    let mut tapped = None;
    for &line in lines {
        let (icon, label, look, answers) = match line {
            SongLine::Relink => (Icon::Search, s.relink_song, Plain, now.missing),
            SongLine::PlayNext => (Icon::Play, s.play_next, Plain, true),
            SongLine::Enqueue => (Icon::Queue, s.add_to_queue, Plain, true),
            SongLine::PlaySimilar => (Icon::Shuffle, s.play_similar, Plain, true),
            SongLine::AddToPlaylist => (Icon::Playlist, s.add_to_playlist, Plain, true),
            SongLine::Rating => (Icon::Tag, now.rating, Plain, true),
            SongLine::Favorite if now.favorite => {
                (Icon::HeartFilled, s.remove_favorite, Plain, true)
            }
            SongLine::Favorite => (Icon::Heart, s.add_favorite, Plain, true),
            SongLine::GoToAlbum => (Icon::Album, s.go_to_album, Plain, true),
            SongLine::GoToArtist => (Icon::Person, s.go_to_artist, Plain, now.artist),
            SongLine::Info => (Icon::Info, s.song_info, Plain, true),
            SongLine::ShowInFolder => (Icon::Folder, s.show_in_finder, Plain, true),
            SongLine::ShowInSongs => (Icon::Note, s.phone_show_in_songs, Plain, true),
            // (The two that are about the song that plays: not said of another one.)
            SongLine::StopAfter => (
                Icon::Pause,
                s.menu_stop_after_current,
                Look::Switch(now.stop_after),
                now.playing,
            ),
            // (Its words say what the next step is; the one that ends the repeating
            // looks like what takes something away.)
            SongLine::Section if now.repeating => (Icon::Repeat, now.section, Warning, now.playing),
            SongLine::Section => (Icon::Repeat, now.section, Plain, now.playing),
            SongLine::Sleep => (Icon::Clock, s.menu_sleep_timer, Plain, true),
            SongLine::RemoveFromQueue => (Icon::Trash, s.remove_from_queue, Warning, true),
            SongLine::RemoveFromPlaylist => (Icon::Trash, s.remove_from_playlist, Warning, true),
            SongLine::RemoveFromLibrary => (Icon::Trash, s.remove_from_library, Warning, true),
        };
        if sheet_line(ui, icon, label, look, answers) {
            tapped = Some(line);
        }
    }
    tapped
}

/// The lines of the sleep timer's sheet: the times it can be set to, and the way
/// to switch off one that is `running`. What was tapped: the minutes after which
/// playing stops, or `None` for no timer.
///
/// "Off" is a line of the sheet whether a timer runs or not: with none it is dimmed
/// and answers nothing. A timer can run out while the sheet is up, and a sheet stands
/// on the bottom of the screen: a line that went then moved every line above it down
/// by one, another time to where "Off" had been (see [`song_lines`] for the same in
/// the sheet of a song).
fn sleep_sheet_lines(ui: &mut Ui, s: &crate::i18n::Strings, running: bool) -> Option<Option<u64>> {
    let mut tapped = None;
    for (minutes, label) in [
        (15, s.sleep_15),
        (30, s.sleep_30),
        (45, s.sleep_45),
        (60, s.sleep_60),
        (90, s.sleep_90),
    ] {
        if sheet_line(ui, Icon::Clock, label, Look::Plain, true) {
            tapped = Some(Some(minutes));
        }
    }
    if sheet_line(ui, Icon::Close, s.sleep_off, Look::Warning, running) {
        tapped = Some(None);
    }
    tapped
}

/// The stars of the rating sheet, of which `current` are given, and under them the
/// way to take them all away: a line of the sheet whether there are stars to take or
/// not (dimmed, and answering nothing, when there are none), so that the stars do not
/// move when the song's stars change under the sheet. The number of stars that was
/// chosen.
fn rating_sheet_lines(ui: &mut Ui, s: &crate::i18n::Strings, current: u8) -> Option<u8> {
    let mut chosen = None;
    ui.vertical_centered(|ui| {
        ui.add_space(6.0);
        chosen = widgets::stars(ui, current, 38.0, Some(s.col_rating));
        ui.add_space(16.0);
    });
    if sheet_line(ui, Icon::Close, s.rating_none, Look::Warning, current > 0) {
        chosen = Some(0);
    }
    chosen
}

/// How a line of a sheet looks, and what it is to a screen reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// A thing to do.
    Plain,
    /// A thing to do that takes something away.
    Warning,
    /// A switch, and whether it is on. One that is on is in the colour it always had
    /// and has a tick at its right, as the choice of a sheet that is on has: its
    /// colour alone told neither a screen reader nor every eye.
    Switch(bool),
}

/// A line of a sheet: an icon and what it does. True when it was tapped. One that
/// does not answer (`answers` false) is dimmed and is never tapped.
fn sheet_line(ui: &mut Ui, icon: Icon, label: &str, look: Look, answers: bool) -> bool {
    let sense = if answers {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), sense);
    response.widget_info(|| match look {
        Look::Switch(on) => egui::WidgetInfo::selected(egui::Role::Switch, answers, on, label),
        Look::Plain | Look::Warning => {
            egui::WidgetInfo::labeled(egui::Role::Button, answers, label)
        }
    });
    if answers && held(ui, &response) {
        ui.painter()
            .rect_filled(rect, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    // (As much as the UI library dims what is disabled.)
    let dimmed = |color: Color32| {
        if answers {
            color
        } else {
            color.gamma_multiply(0.5)
        }
    };
    let on = look == Look::Switch(true);
    let marked = on || look == Look::Warning;
    let color = dimmed(if marked {
        Color32::from_rgb(0xE0, 0x55, 0x55)
    } else {
        ui.visuals().strong_text_color()
    });
    icons::paint(
        ui.painter(),
        Rect::from_center_size(
            pos2(rect.left() + SIDE + 14.0, rect.center().y),
            egui::Vec2::splat(22.0),
        ),
        icon,
        if marked {
            color
        } else {
            dimmed(theme::accent(ui.visuals().dark_mode))
        },
    );
    let mut right = rect.right() - SIDE;
    if on {
        icons::paint(
            ui.painter(),
            Rect::from_center_size(pos2(right - 14.0, rect.center().y), egui::Vec2::splat(20.0)),
            Icon::Check,
            color,
        );
        right -= 34.0;
    }
    // (One line, cut off with an ellipsis at the sheet's edge: a long playlist's
    // name would run off the screen, or past the sheet onto what is dimmed.)
    let left = rect.left() + SIDE + 44.0;
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font(17.0), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width((right - left).max(20.0));
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(
        pos2(left, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    response.clicked()
}

/// A window that lies over these screens and takes the touches and the keys while it
/// is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    /// A question, or a name that is asked for.
    Dialog,
    /// The form of a network folder.
    FolderForm,
    /// The conditions of a smart playlist.
    SmartEditor,
    /// Where a missing song is linked to a file.
    Relink,
    /// The songs that are in the library more than once.
    Duplicates,
    /// Where songs' album details are corrected.
    Correct,
}

/// Those windows, in the order they are drawn in: a later one lies over an earlier one,
/// and it is the one the UI library takes for the topmost (its Escape closes that one).
/// [`OneumApp::phone_frame`] draws them from this list and the system's Back goes
/// through it from its end, so that the two cannot come apart: a window that is added
/// here is drawn, and is what Back closes before anything behind it.
const WINDOWS: [Window; 6] = [
    Window::Dialog,
    Window::FolderForm,
    Window::SmartEditor,
    Window::Relink,
    Window::Duplicates,
    Window::Correct,
];

/// What is open on these screens, as far as the system's Back and the keys that act
/// on the pages need to know it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Shown {
    /// A menu of choices of the UI library is open (the drop-down of a setting).
    popup: bool,
    /// Which of [`WINDOWS`] are open, in its order.
    windows: [bool; WINDOWS.len()],
    /// A form is open, as `OneumApp::form_open` says it to everything that keeps
    /// away from what is behind a form. Kept beside `windows` on purpose: a form that
    /// is added there and not to [`WINDOWS`] is still not passed over.
    form: bool,
    sheet: bool,
    /// A field or a button has the keyboard.
    focused: bool,
    player: bool,
    /// Entries of the queue are being chosen (in the player).
    queue_selecting: bool,
    /// Songs of a list are being chosen.
    selecting: bool,
    /// The search field of the list that is seen is out.
    searching: bool,
    /// A page lies above the first one of the tab.
    page: bool,
    first_tab: bool,
}

/// What the system's Back acts on: the topmost of what is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Back {
    /// The menu of choices goes.
    Popup,
    /// This window is closed.
    Window(Window),
    /// A form is open that [`WINDOWS`] does not hold: nothing behind it is touched.
    Nothing,
    /// The sheet goes back down.
    Sheet,
    /// What is typed into gives up the keyboard.
    Keyboard,
    /// The choosing of entries of the queue ends.
    QueueSelection,
    /// The player is put away.
    Player,
    /// The choosing of songs ends.
    Selection,
    /// The list's search field is put away, with what it looked for.
    ListSearch,
    /// The page is left (a folder of a media server: for the one above it).
    Page,
    /// The first tab is shown.
    FirstTab,
    /// The app steps back behind what was there before.
    Leave,
}

impl Shown {
    /// The topmost window that is open.
    fn window(&self) -> Option<Window> {
        WINDOWS
            .into_iter()
            .zip(self.windows)
            .rev()
            .find_map(|(window, open)| open.then_some(window))
    }

    /// Whether a window or a sheet lies over the pages and the player: the keys and
    /// the gestures are its own then, and nothing behind it answers them.
    fn covered(&self) -> bool {
        self.window().is_some() || self.form || self.sheet
    }

    /// What the system's Back acts on: what lies topmost goes first. A menu of choices
    /// lies over whatever it was opened in; then the windows, the one drawn last
    /// first; then the sheet, the keyboard and the player; then what a list is in the
    /// middle of (choosing songs, its search); then the page, then the tab. On the
    /// first page of the first tab the app itself steps back.
    ///
    /// (A notice above the bars is in the way of nothing and is not what Back is
    /// for: it has its own cross, and one that waits for an answer stays until it has
    /// it.)
    fn back(&self) -> Back {
        if self.popup {
            Back::Popup
        } else if let Some(window) = self.window() {
            Back::Window(window)
        } else if self.form {
            Back::Nothing
        } else if self.sheet {
            Back::Sheet
        } else if self.focused {
            Back::Keyboard
        } else if self.player && self.queue_selecting {
            Back::QueueSelection
        } else if self.player {
            Back::Player
        } else if self.selecting {
            Back::Selection
        } else if self.searching {
            Back::ListSearch
        } else if self.page {
            Back::Page
        } else if !self.first_tab {
            Back::FirstTab
        } else {
            Back::Leave
        }
    }
}

/// A list whose rows can be carried to another place in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReorderList {
    /// The queue, in the player.
    Queue,
    /// The songs of this playlist, on its page.
    Playlist(i64),
}

/// A row that is being carried to another place in its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Reorder {
    list: ReorderList,
    /// The row itself: the entry of the queue, the item of the playlist. Where it
    /// stands can change under the finger (a song before it is taken out of the queue,
    /// a scan takes one out of the library); what it is does not.
    key: u64,
    /// Where the row stood when its list was last drawn, and the gap it would go to if
    /// it were let go of now (0 is before the first row).
    from: usize,
    to: usize,
    /// The pass of the UI in which its list was last drawn (see `Phone::carried`).
    seen: u64,
}

/// Which of the full player's controls there is room for, and where.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Controls {
    /// All of them: the song, the seek bar, the buttons and the volume.
    All(Rect),
    /// The row of buttons alone.
    Buttons(Rect),
    None,
}

/// Where the parts of the full player lie below its bar.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlayerLayout {
    /// The cover, or what is shown in its place (without a size where the window is
    /// too low for a cover).
    art: Rect,
    controls: Controls,
}

/// Shares out `body`, what the full player has below its bar, while it shows `view`.
/// (The queue takes all of it and asks for none of this.)
fn player_layout(body: Rect, view: PlayerView) -> PlayerLayout {
    // A screen that is wider than it is tall (a phone on its side) has no room for
    // the controls below the cover: there the cover stands at the left and they beside
    // it. (Only where they have the room they need beside it: a small screen that is
    // nearly square, like the outer one of a phone that folds, is wider than it is
    // tall and still too narrow for that. Its buttons would lie on each other.)
    let wide_side = (body.height() - 2.0 * 14.0)
        .min(body.width() * 0.42)
        .max(120.0);
    let wide = body.width() > body.height() * 1.25
        && body.width() - 3.0 * 28.0 - wide_side >= CONTROLS_MIN_WIDTH;
    // The cover has what the controls leave of the height. Where that is too little
    // for a cover (a small screen), there is none: the controls are what the screen is
    // for.
    let room = body.height() - CONTROLS - 16.0;
    let side = if wide {
        wide_side
    } else {
        let side = (body.width() - 2.0 * 28.0).min(room);
        if side < COVER_MIN_SIDE { 0.0 } else { side }
    };
    // The words and the meters are what the listener asked to see: in a low window
    // (half of a split screen) they do not go with the cover. They have the window,
    // and of the controls the buttons stay, where there is room for those.
    if matches!(view, PlayerView::Lyrics | PlayerView::Meters) && side < VIEW_MIN_SIDE {
        let inner = body.shrink2(vec2(SIDE, 0.0));
        let buttons = inner.height() - TRANSPORT - 8.0 >= VIEW_MIN_HEIGHT;
        let end = if buttons {
            inner.bottom() - TRANSPORT
        } else {
            inner.bottom()
        };
        return PlayerLayout {
            art: Rect::from_min_max(inner.min, pos2(inner.right(), end - 8.0)),
            controls: if buttons {
                Controls::Buttons(Rect::from_min_max(pos2(inner.left(), end), inner.max))
            } else {
                Controls::None
            },
        };
    }
    if wide {
        let art = Rect::from_center_size(
            pos2(body.left() + 28.0 + side / 2.0, body.center().y),
            egui::Vec2::splat(side),
        );
        let top = (body.center().y - CONTROLS / 2.0).max(body.top());
        let column = Rect::from_min_max(
            pos2(art.right() + 28.0, top),
            pos2(body.right() - 28.0, body.bottom()),
        );
        return PlayerLayout {
            art,
            controls: Controls::All(column),
        };
    }
    // What the screen has to spare is shared out above and below the cover.
    let spare = (room - side).max(0.0);
    let art = Rect::from_center_size(
        pos2(body.center().x, body.top() + 8.0 + spare * 0.3 + side / 2.0),
        egui::Vec2::splat(side),
    );
    let top = if side > 0.0 {
        art.bottom() + 16.0 + spare * 0.3
    } else {
        body.top() + ((body.height() - CONTROLS) / 2.0).max(0.0)
    };
    let column = Rect::from_min_max(
        pos2(body.left() + 28.0, top),
        pos2(body.right() - 28.0, body.bottom()),
    );
    PlayerLayout {
        art,
        controls: Controls::All(column),
    }
}

/// How wide each of the two dials of the meters is, `gap` apart in a deck of the size
/// `deck` that keeps `below` free under them: as wide as fits beside the other, and
/// no taller than there is room for (a deck in a low window is wide and not tall).
fn dial_width(deck: egui::Vec2, gap: f32, below: f32) -> f32 {
    let beside = (deck.x - gap) / 2.0;
    let tall = (deck.y - below).max(0.0) * meter::DIAL_ASPECT;
    beside.min(tall)
}

/// What the player shows in the place of the cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PlayerView {
    #[default]
    Cover,
    /// The VU meters and the spectrum, with where the sound comes from and goes to.
    Meters,
    Lyrics,
    Queue,
}

/// A change of page that is being shown: the new page slides in over the old one, or
/// off it when going back.
struct Transition {
    /// The other page of the two: the one left behind going forward, the one that is
    /// leaving going back. `None` is the first page of the tab.
    other: Option<Page>,
    forward: bool,
    started: Instant,
    /// How far it had come when it began (a page dragged back and let go is part of
    /// the way already).
    from: f32,
}

/// How long a page takes to slide in or out, in seconds.
const TRANSITION: f32 = 0.30;
/// How long a sheet takes to go back down, in seconds.
const SHEET_FALL: f32 = 0.20;
/// The most a sheet is wide (in points).
const SHEET_WIDTH: f32 = 520.0;
/// How long the player and a sheet take to come up.
const RISE: f32 = 0.30;

/// Fast at first, slowing into place.
fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// The state of the phone screens.
pub(super) struct Phone {
    tab: Tab,
    /// The pages above the first one of each tab, in the order of [`TABS`].
    stacks: [Vec<Page>; 4],
    player_open: bool,
    player_view: PlayerView,
    sheet: Option<Sheet>,
    query: String,
    search_kind: SearchKind,
    search_rows: Vec<Row>,
    /// What `search_rows` was made from: library and playlist generations, query, kind.
    search_built: Option<(u64, u64, String, SearchKind)>,
    focus_search: bool,
    /// How far the search results were scrolled when last drawn.
    search_offset: f32,
    /// The view the rest of the app last asked for (`OneumApp::go`), as it was followed.
    seen_nav: Nav,
    /// How many favourites the library has: (library generation, count).
    favorites: Option<(u64, usize)>,
    /// What went wrong drawing the meters, once it has: they are not tried again in
    /// this run (see `phone_meters_guarded`).
    meters_failed: Option<String>,
    /// A verification script asked for the meters to fail once (`fail meters`), to see
    /// that the app survives it.
    fail_meters: bool,
    transition: Option<Transition>,
    /// How far the open page has been pulled back from the left edge, in points, and
    /// whether a finger is still on it.
    back_drag: f32,
    back_dragging: bool,
    /// How far the player has been pulled down.
    player_drag: f32,
    player_dragging: bool,
    /// When the sheet that is up came up, how tall it was when last drawn, and how far
    /// it has been pulled down.
    sheet_since: Option<Instant>,
    /// The sheet that was drawn in the frame before: one that comes up anew begins at
    /// its top, and takes the keyboard from a field that had it.
    sheet_drawn: Option<Sheet>,
    sheet_height: f32,
    sheet_drag: f32,
    sheet_dragging: bool,
    /// Since when the sheet has been on its way down, and which one that was.
    sheet_leaving: Option<(Instant, Sheet)>,
    /// The song whose words were last drawn (the entry of the queue it is), and the
    /// line of them that was being sung then.
    lyrics_of: Option<u64>,
    lyrics_line: Option<usize>,
    /// The list in which several songs are being chosen.
    selecting: Option<Nav>,
    reorder: Option<Reorder>,
    /// The list whose own search field is shown (it is also shown while it holds a
    /// search), and whether that field is to get the keyboard.
    searching: Option<Nav>,
    focus_list_search: bool,
    /// A song to bring into view in the list of this view when it is next drawn.
    reveal: Option<(Nav, TrackId)>,
    /// Several entries of the queue are being chosen.
    queue_selecting: bool,
    /// Whether music folders can be read (Android's "all files access"), and when that
    /// was last asked of the system.
    storage_access: Option<(Instant, bool)>,
}

impl Phone {
    /// See the field of that name.
    pub(super) fn fail_meters(&mut self) {
        self.fail_meters = true;
    }

    pub(super) fn new() -> Self {
        Self {
            tab: Tab::Library,
            stacks: Default::default(),
            player_open: false,
            player_view: PlayerView::default(),
            sheet: None,
            query: String::new(),
            search_kind: SearchKind::default(),
            search_rows: Vec::new(),
            search_built: None,
            focus_search: false,
            search_offset: 0.0,
            seen_nav: Nav::Songs,
            favorites: None,
            meters_failed: None,
            fail_meters: false,
            transition: None,
            back_drag: 0.0,
            back_dragging: false,
            player_drag: 0.0,
            player_dragging: false,
            sheet_since: None,
            sheet_drawn: None,
            sheet_height: 0.0,
            sheet_drag: 0.0,
            sheet_dragging: false,
            sheet_leaving: None,
            lyrics_of: None,
            lyrics_line: None,
            selecting: None,
            reorder: None,
            searching: None,
            focus_list_search: false,
            reveal: None,
            queue_selecting: false,
            storage_access: None,
        }
    }

    fn tab_index(&self) -> usize {
        TABS.iter().position(|t| *t == self.tab).unwrap_or(0)
    }

    fn stack(&mut self) -> &mut Vec<Page> {
        let index = self.tab_index();
        &mut self.stacks[index]
    }

    fn page(&self) -> Option<&Page> {
        self.stacks[self.tab_index()].last()
    }

    /// Whether several songs are being chosen in the list of `nav`.
    pub(super) fn chooses_in(&self, nav: &Nav) -> bool {
        self.selecting.as_ref() == Some(nav)
    }

    /// Whether the page that is seen is the list of `nav`.
    fn sees(&self, nav: Option<&Nav>) -> bool {
        matches!((nav, self.page()), (Some(nav), Some(Page::List(seen))) if nav == seen)
    }

    /// Takes away the pages of lists that are no more (`there` says no to them), and
    /// with them what they were in the middle of.
    fn keep_lists(&mut self, there: impl Fn(&Nav) -> bool) {
        let gone = |page: &Page| matches!(page, Page::List(nav) if !there(nav));
        // (What slides stops with the page that goes: under it is the very page it
        // slides over, which would be drawn beside itself.)
        if self.page().is_some_and(gone) {
            self.transition = None;
        }
        self.transition
            .take_if(|transition| transition.other.as_ref().is_some_and(gone));
        for stack in &mut self.stacks {
            stack.retain(|page| !gone(page));
        }
        self.selecting.take_if(|nav| !there(nav));
        self.searching.take_if(|nav| !there(nav));
    }

    /// Whether the list of `nav` is what is on the screen: on the open tab, and with
    /// the player down.
    pub(super) fn shows(&self, nav: &Nav) -> bool {
        !self.player_open && self.sees(Some(nav))
    }

    /// An album is another one now (`moved`: its key before, and now): its pages on
    /// every tab are the pages of that one, where they are, with what they and the
    /// sheets were in the middle of (see `OneumApp::album_pages_follow`).
    pub(super) fn follow_album(&mut self, moved: (u64, u64)) {
        let page_follows = |page: &mut Page| {
            if let Page::List(nav) = page {
                nav.follow_album(moved);
            }
        };
        for stack in &mut self.stacks {
            stack.iter_mut().for_each(page_follows);
            // (The page that is another one's now can have been opened from that one.)
            stack.dedup();
        }
        if let Some(transition) = &mut self.transition {
            transition.other.iter_mut().for_each(page_follows);
        }
        // (One page is not drawn twice.)
        let open = self.page().cloned();
        self.transition
            .take_if(|transition| open.is_some() && transition.other == open);
        self.seen_nav.follow_album(moved);
        for nav in [&mut self.selecting, &mut self.searching]
            .into_iter()
            .flatten()
        {
            nav.follow_album(moved);
        }
        if let Some((nav, _)) = &mut self.reveal {
            nav.follow_album(moved);
        }
        let leaving = self.sheet_leaving.as_mut().map(|(_, sheet)| sheet);
        for sheet in [self.sheet.as_mut(), self.sheet_drawn.as_mut(), leaving]
            .into_iter()
            .flatten()
        {
            sheet.follow_album(moved);
        }
    }

    /// Whether a page of Settings is among the pages of any tab (shown, or under
    /// another page).
    pub(super) fn holds_settings(&self) -> bool {
        self.stacks
            .iter()
            .flatten()
            .any(|page| matches!(page, Page::Settings(_)))
    }

    /// Puts `page` above the ones of the open tab; it slides in.
    fn push(&mut self, page: Page) {
        let was = self.page().cloned();
        if was.as_ref() == Some(&page) {
            return;
        }
        self.stack().push(page);
        self.selecting = None;
        self.reorder = None;
        self.searching = None;
        self.transition = Some(Transition {
            other: was,
            forward: true,
            started: Instant::now(),
            from: 0.0,
        });
    }

    /// Goes back a page; the one that is left slides off. `from` is how far it has
    /// been pulled off already (0 for the back button).
    fn pop(&mut self, from: f32) {
        if let Some(page) = self.stack().pop() {
            self.transition = Some(Transition {
                other: Some(page),
                forward: false,
                started: Instant::now(),
                from: from.clamp(0.0, 1.0),
            });
        }
        self.back_drag = 0.0;
        self.back_dragging = false;
        self.selecting = None;
        self.reorder = None;
        self.searching = None;
    }

    /// Goes back a page, as the back button, the system's Back and a pull from the
    /// left edge do (see `pop`). False when the page stays: a correction is being
    /// edited on it (`editing`), and what was not saved of that would go with the
    /// page, without a word. Settings on a desk do not close either while their
    /// editor is open (`OneumApp::settings_may_close`): the editor has its own Save
    /// and Cancel.
    ///
    /// Every way out of a page goes through here or through [`Phone::go_first`]. (The
    /// pages of a tab stay when another tab is shown: that is no way out of them.)
    fn go_back(&mut self, from: f32, editing: bool) -> bool {
        if editing && self.page() == Some(&EDITOR_PAGE) {
            // (A page that was pulled from the edge settles back where it was.)
            self.back_dragging = false;
            return false;
        }
        self.pop(from);
        true
    }

    /// Shows the first page of the open tab, as a tap on its tab does. False when the
    /// pages above it stay: one of them is the page of a correction that is being
    /// edited (see [`Phone::go_back`]).
    fn go_first(&mut self, editing: bool) -> bool {
        if editing && self.stacks[self.tab_index()].contains(&EDITOR_PAGE) {
            return false;
        }
        self.show_tab(self.tab);
        true
    }

    /// Shows the first page of `tab`, whichever tab is open, and whatever page of it
    /// was. (Not for a page that is not to be left: see [`Phone::go_first`].)
    fn show_first(&mut self, tab: Tab) {
        self.show_tab(tab);
        self.stack().clear();
    }

    /// Shows another tab (or the first page of the one that is open).
    fn show_tab(&mut self, tab: Tab) {
        if self.tab == tab {
            self.stack().clear();
        } else {
            self.tab = tab;
        }
        self.transition = None;
        self.back_drag = 0.0;
        self.back_dragging = false;
        self.selecting = None;
        self.reorder = None;
        // (A list's search field that was opened on the tab that is left: Back would
        // otherwise be spent on putting it away, out of sight.)
        self.searching = None;
    }

    /// The words of a song where they scroll, in the place of the cover: `lyrics` are
    /// those of `song` (the entry of the queue that plays), and `current` is the line
    /// that is being sung, where they have time stamps. That line is brought to the
    /// middle when it is another one than when the words were last drawn. A tap on a
    /// line says the place in the song to go to, in milliseconds.
    ///
    /// The words of another song than the one that was last drawn are shown from
    /// their beginning: where the view stood is a place among the words of the song
    /// before (far down, where that one ended).
    fn lyrics_words(
        &mut self,
        ui: &mut Ui,
        s: &crate::i18n::Strings,
        song: u64,
        lyrics: &crate::library::lyrics::Lyrics,
        found_online: bool,
        current: Option<usize>,
    ) -> Option<u64> {
        let from_top = self.lyrics_of != Some(song);
        if from_top {
            self.lyrics_of = Some(song);
            self.lyrics_line = None;
        }
        let line_changed = self.lyrics_line != current;
        self.lyrics_line = current;
        let dim = theme::dim(ui);
        let strong = ui.visuals().strong_text_color();
        let accent = theme::accent(ui.visuals().dark_mode);
        let mut seek = None;
        let mut area = egui::ScrollArea::vertical()
            .id_salt("phone-lyrics-words")
            .auto_shrink(false);
        if from_top {
            area = area.vertical_scroll_offset(0.0);
        }
        area.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 9.0;
            ui.set_width(ui.available_width());
            let Some(lines) = lyrics.timed.as_ref() else {
                ui.add(
                    egui::Label::new(RichText::new(&lyrics.plain).font(font(17.0)).color(strong))
                        .wrap(),
                );
                if found_online {
                    ui.label(
                        RichText::new(s.lyrics_found_online)
                            .font(font(12.0))
                            .color(dim),
                    );
                }
                return;
            };
            for (index, line) in lines.iter().enumerate() {
                // A stamp without words is a pause in the singing.
                let words = if line.text.is_empty() {
                    "♪"
                } else {
                    &line.text
                };
                let is_current = current == Some(index);
                let sung = current.is_some_and(|now| index < now);
                let text = if is_current {
                    RichText::new(words)
                        .font(theme::semibold(20.0))
                        .color(accent)
                } else if sung {
                    RichText::new(words).font(font(17.0)).color(dim)
                } else {
                    RichText::new(words)
                        .font(font(17.0))
                        .color(strong.gamma_multiply(0.85))
                };
                let response = ui.add(egui::Label::new(text).wrap().sense(Sense::click()));
                if is_current && line_changed {
                    response.scroll_to_me(Some(Align::Center));
                }
                let mut tapped = response.clicked();
                // A translation or pronunciation of the same moment, under it.
                for also in &line.also {
                    let color = if is_current {
                        accent.gamma_multiply(0.75)
                    } else {
                        dim
                    };
                    tapped |= ui
                        .add(
                            egui::Label::new(RichText::new(also).font(font(14.0)).color(color))
                                .wrap()
                                .sense(Sense::click()),
                        )
                        .clicked();
                }
                if tapped {
                    seek = Some(u64::from(line.at_ms));
                }
            }
            if found_online {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(s.lyrics_found_online)
                        .font(font(12.0))
                        .color(dim),
                );
            }
        });
        seek
    }

    /// What is on screen, for verification dumps.
    pub(super) fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "tab": format!("{:?}", self.tab),
            "page": self.page().map(|page| format!("{page:?}")),
            "depth": self.stacks.iter().map(Vec::len).collect::<Vec<_>>(),
            "player_open": self.player_open,
            "player_view": format!("{:?}", self.player_view),
            "queue_open": self.player_view == PlayerView::Queue,
            "sheet": self.sheet.as_ref().map(|sheet| format!("{sheet:?}")),
            "query": self.query,
            "search_rows": self.search_rows.len(),
            "moving": self.transition.is_some(),
            "selecting": self.selecting.as_ref().map(|nav| format!("{nav:?}")),
            "searching": self.searching.as_ref().map(|nav| format!("{nav:?}")),
            "queue_selecting": self.queue_selecting,
            "carrying": self.reorder.map(|carried| (carried.from, carried.to)),
        })
    }
}

/// The scroll area of the list of `nav` on its page, shown from its top when `top`.
fn list_area(nav: &Nav, top: bool) -> egui::ScrollArea {
    let area = egui::ScrollArea::vertical().id_salt(("phone-list", nav));
    if top {
        area.vertical_scroll_offset(0.0)
    } else {
        area
    }
}

/// Lays out `count` rows of `height` below what is there and calls `row` for those in
/// view, each with a `Ui` of its own.
///
/// `list` names the list: two lists on one page (the folders of a folder above its
/// songs, playlists above smart playlists) must not share the ids of their rows.
/// Returns where the rows are, all of them (also those out of view).
fn virtual_rows(
    ui: &mut Ui,
    list: &'static str,
    count: usize,
    height: f32,
    mut row: impl FnMut(&mut Ui, usize),
) -> Rect {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, count as f32 * height), Sense::hover());
    let clip = ui.clip_rect();
    let first = ((clip.top() - rect.top()) / height).floor().max(0.0) as usize;
    let last = (((clip.bottom() - rect.top()) / height).ceil().max(0.0) as usize).min(count);
    for index in first..last {
        let row_rect = Rect::from_min_size(
            pos2(rect.left(), rect.top() + index as f32 * height),
            vec2(width, height),
        );
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt((list, index))
                .max_rect(row_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        row(&mut child, index);
    }
    rect
}

/// What a page or a sheet that was pulled aside and let go has left of `pulled` in this
/// frame on its way back to where it was (asks for the next frame until it is there).
fn settle(ctx: &egui::Context, pulled: f32) -> f32 {
    let dt = ctx.input(|i| i.stable_dt).min(0.05);
    let left = pulled * (-dt * 18.0).exp();
    if left < 0.5 {
        0.0
    } else {
        ctx.request_repaint();
        left
    }
}

/// Darkens `rect` a little: a page that another one lies over.
fn shade(ui: &Ui, rect: Rect, amount: f32) {
    let alpha = (amount.clamp(0.0, 1.0) * 255.0) as u8;
    if alpha > 0 {
        ui.painter()
            .rect_filled(rect, 0.0, Color32::from_black_alpha(alpha));
    }
}

/// A button of the bar at the top of a page or of the player: an icon in a square a
/// finger can hit. True when it was tapped.
fn bar_button(
    ui: &mut Ui,
    id_salt: &'static str,
    centre: egui::Pos2,
    icon: Icon,
    label: &str,
    color: Color32,
) -> bool {
    let rect = Rect::from_center_size(centre, egui::Vec2::splat(TOUCH));
    let response = ui.interact(rect, ui.scope_id().with(id_salt), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let color = if held(ui, &response) {
        color.gamma_multiply(0.6)
    } else {
        color
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(centre, egui::Vec2::splat(23.0)),
        icon,
        color,
    );
    response.clicked()
}

/// True while a finger rests on what `response` is of: after a moment, because a touch
/// that begins a scroll must not light a row up, and only until the finger moves away.
fn held(ui: &Ui, response: &egui::Response) -> bool {
    if !response.is_pointer_button_down_on() {
        return false;
    }
    let (origin, at, since, now) = ui.input(|i| {
        (
            i.pointer.press_origin(),
            i.pointer.interact_pos(),
            i.pointer.press_start_time(),
            i.time,
        )
    });
    let moved = matches!((origin, at), (Some(a), Some(b)) if (b - a).length() > 6.0);
    let rested = since.is_some_and(|since| now - since > 0.07);
    if !moved && !rested {
        ui.ctx().request_repaint_after(Duration::from_millis(40));
    }
    !moved && rested
}

/// A row that can be tapped: the response of the whole row, and whether the finger
/// rests on it.
fn row_response(ui: &mut Ui, id_salt: &'static str) -> egui::Response {
    let rect = ui.max_rect();
    let response = ui.interact(rect, ui.scope_id().with(id_salt), Sense::click());
    if held(ui, &response) {
        ui.painter()
            .rect_filled(rect, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    response
}

/// What a screen reader is told of a row of songs: its title, and that it can be
/// pressed. While several rows are being chosen (`chosen`: whether this one is) it
/// is a box that is ticked or not: the circle at the row's left says so to the eye
/// only.
fn song_row_info(response: &egui::Response, title: &str, chosen: Option<bool>) {
    response.widget_info(|| match chosen {
        Some(chosen) => egui::WidgetInfo::selected(egui::Role::CheckBox, true, chosen, title),
        None => egui::WidgetInfo::labeled(egui::Role::Button, true, title),
    });
}

/// The hairline below a row, starting at `left`.
fn row_line(ui: &Ui, left: f32) {
    let rect = ui.max_rect();
    ui.painter().hline(
        left..=rect.right(),
        rect.bottom() - 0.5,
        egui::Stroke::new(1.0, widgets::divider_color(ui)),
    );
}

/// Two lines of text in `rect`, each cut off with an ellipsis: a title and what is
/// said below it.
fn two_lines(ui: &mut Ui, rect: Rect, title: RichText, below: Option<RichText>) {
    let lines = if below.is_some() { 2.0 } else { 1.0 };
    let block = 21.0 + (lines - 1.0) * 19.0;
    let text_rect = Rect::from_min_max(
        pos2(rect.left(), rect.center().y - block / 2.0),
        pos2(rect.right().max(rect.left() + 20.0), rect.bottom()),
    );
    let mut text = ui.new_child(
        UiBuilder::new()
            .max_rect(text_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    text.spacing_mut().item_spacing.y = 1.0;
    text.add(egui::Label::new(title).truncate());
    if let Some(below) = below {
        text.add(egui::Label::new(below).truncate());
    }
}

/// A round "more" button at the right end of a row. True when it was tapped.
fn more_button(ui: &mut Ui, label: &str, rect: Rect) -> bool {
    let button = Rect::from_center_size(
        pos2(rect.right() - SIDE - 14.0, rect.center().y),
        egui::Vec2::splat(TOUCH),
    );
    let response = ui.interact(button, ui.scope_id().with("more"), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let color = if response.is_pointer_button_down_on() {
        ui.visuals().strong_text_color()
    } else {
        theme::dim(ui)
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(button.center(), egui::Vec2::splat(22.0)),
        Icon::More,
        color,
    );
    response.clicked()
}

/// A filled button with an icon and a word, as wide as `width`.
fn pill_button(ui: &mut Ui, icon: Icon, label: &str, width: f32, filled: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 46.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let dark = ui.visuals().dark_mode;
    let accent = theme::accent(dark);
    let (fill, ink) = if filled {
        let ink = if dark {
            Color32::from_rgb(0x14, 0x14, 0x18)
        } else {
            Color32::WHITE
        };
        (accent, ink)
    } else {
        (ui.visuals().faint_bg_color, accent)
    };
    let fill = if response.is_pointer_button_down_on() {
        fill.gamma_multiply(0.8)
    } else {
        fill
    };
    ui.painter().rect_filled(rect, 12.0, fill);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), theme::semibold(16.0), ink);
    let content = 18.0 + 8.0 + galley.size().x;
    let left = rect.center().x - content / 2.0;
    icons::paint(
        ui.painter(),
        Rect::from_min_size(pos2(left, rect.center().y - 9.0), egui::Vec2::splat(18.0)),
        icon,
        ink,
    );
    ui.painter().galley(
        pos2(left + 26.0, rect.center().y - galley.size().y / 2.0),
        galley,
        ink,
    );
    response
}

/// A small heading above a group of rows.
fn small_heading(ui: &mut Ui, text: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    ui.painter().text(
        pos2(rect.left() + SIDE, rect.bottom() - 9.0),
        Align2::LEFT_CENTER,
        text,
        theme::semibold(13.0),
        theme::dim(ui),
    );
}

/// The sheet of what can be done with what a pin leads to.
fn pin_sheet(pin: &Pin) -> Sheet {
    match pin {
        Pin::Album(key) => Sheet::Album(*key),
        Pin::Artist(name) => Sheet::Artist(name.clone()),
        Pin::Genre(name) => Sheet::Name(NameKind::Genre, name.clone()),
        Pin::Composer(name) => Sheet::Name(NameKind::Composer, name.clone()),
        Pin::Playlist(id) => Sheet::Playlist(*id),
        Pin::Smart(name) => Sheet::Smart(name.clone()),
    }
}

/// The circle at the left of a row while songs are being chosen: empty, or filled
/// with a tick.
fn choice_circle(ui: &Ui, centre: egui::Pos2, on: bool) {
    let accent = theme::accent(ui.visuals().dark_mode);
    if on {
        ui.painter().circle_filled(centre, 11.0, accent);
        let ink = if ui.visuals().dark_mode {
            Color32::from_rgb(0x14, 0x14, 0x18)
        } else {
            Color32::WHITE
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(centre, egui::Vec2::splat(14.0)),
            Icon::Check,
            ink,
        );
    } else {
        ui.painter().circle_stroke(
            centre,
            11.0,
            egui::Stroke::new(1.5, ui.visuals().weak_text_color()),
        );
    }
}

/// What a song row says below its title.
fn artist_line<'a>(track: &'a Track, unknown: &'a str) -> &'a str {
    if track.artist.is_empty() {
        unknown
    } else {
        &track.artist
    }
}

/// What is said after a scan that was asked for when a music folder may not be read. A
/// desk is told where its system gives the consent. A phone (`phone`) is told what is
/// done there: where reading music takes a right of the system (`by_right`: Android)
/// that right is given from the app's settings; elsewhere (an iPhone) the folder was
/// linked, and is linked again.
pub(super) fn folder_denied_words(
    s: &'static crate::i18n::Strings,
    phone: bool,
    by_right: bool,
) -> &'static str {
    match (phone, by_right) {
        (false, _) => s.notice_folder_permission,
        (true, true) => s.phone_folder_no_access,
        (true, false) => s.phone_linked_no_access,
    }
}

/// What is said while a scan that was asked for finds nothing for a long time. On a
/// desk that is most likely the system asking whether the folder may be read; a phone
/// asks no such thing while a folder is read, there it is the folder that is slow.
pub(super) fn scan_waiting_words(s: &'static crate::i18n::Strings, phone: bool) -> &'static str {
    if phone {
        s.phone_scan_slow
    } else {
        s.scan_waiting_permission
    }
}

/// Whether the pages of the library have a place for this song: the page of its album,
/// those of its genres, its row among all songs. Not a song of a media server or of a
/// network folder: it plays without being in the library, and a page that was opened
/// for it would be an empty one.
fn in_library(track: &Track) -> bool {
    !crate::library::Library::is_remote(track.id)
}

/// The song that plays, in the player: its title, and below it who it is by and what
/// it is on. A tap on it leads to its album, where the library has that: true when it
/// was tapped then. (Of another song nothing says that it leads there, to a screen
/// reader either.)
fn player_title(ui: &mut Ui, s: &crate::i18n::Strings, rect: Rect, track: Option<&Track>) -> bool {
    let (title, below) = match track {
        Some(track) => {
            let artist = artist_line(track, s.unknown_artist);
            let below = if track.album.is_empty() {
                artist.to_string()
            } else {
                format!("{artist} — {}", track.album)
            };
            (track.title.clone(), below)
        }
        None => (String::new(), String::new()),
    };
    // Only a title that leads on is something to press. (A screen reader is told what
    // it is: the song, and that a tap goes to its album. Of another song the two
    // lines of text say what plays, to a screen reader as well.)
    let to_album = track.is_some_and(in_library) && {
        let response = ui.interact(
            rect,
            ui.scope_id().with("phone-player-text"),
            Sense::click(),
        );
        let said = format!("{title}, {below}. {}", s.go_to_album);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &said));
        response.clicked()
    };
    two_lines(
        ui,
        rect,
        RichText::new(title)
            .font(theme::semibold(20.0))
            .color(ui.visuals().strong_text_color()),
        Some(RichText::new(below).font(font(15.0)).color(theme::dim(ui))),
    );
    to_album
}

impl OneumApp {
    /// One frame of the phone screens.
    pub(super) fn phone_frame(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.phone_follow_nav();
        // (A row whose list is no longer drawn is carried no more: forgotten here, so
        // that nothing takes it for carried in this pass.)
        self.phone.carried(&ctx);
        // The system's Back (a gesture or a button on Android).
        // (Once per press: a key that is held goes back one step, not page after page.)
        let back = ctx.input_mut(|i| {
            let pressed = self.key_presses.pressed(i, egui::Key::BrowserBack);
            i.consume_key(egui::Modifiers::NONE, egui::Key::BrowserBack) && pressed
        });
        if back {
            self.phone_back(&ctx);
        }
        let full = ctx.viewport_rect();
        let safe = ctx.content_rect();
        ui.painter().rect_filled(full, 0.0, ui.visuals().panel_fill);
        let mut actions: Vec<Action> = Vec::new();

        if self.player.current.is_none() {
            self.phone.player_open = false;
        }
        // How far up the player is: 0 put away, 1 over the whole screen.
        let up = ctx.animate_bool_with_time_and_easing(
            egui::Id::unique("phone-player-up"),
            self.phone.player_open,
            RISE,
            ease_out,
        );
        let mut above_bars = safe.bottom();
        // The on-screen keyboard covers the lower end of the screen: while it is up
        // the page ends above it, and the bars it would cover are left out.
        let keyboard = crate::platform::window::keyboard_height();
        // Under the player once it is all the way up, nothing needs drawing.
        if up < 1.0 || self.phone.player_drag > 0.0 {
            // Both bars run from edge to edge; what is on them keeps to the safe part
            // (a phone on its side has its camera at one end).
            let tab_bar = Rect::from_min_max(pos2(full.left(), safe.bottom() - TAB_BAR), full.max);
            let playing = self.player.current.is_some() && keyboard <= 0.0;
            // A screen that lies on its side has little height: there the song that
            // plays shares the line of the tabs instead of lying above it.
            let beside = playing && full.width() > full.height();
            let split = safe.left() + safe.width() * 0.5;
            let tabs = if beside {
                Rect::from_min_max(
                    pos2(safe.left(), tab_bar.top()),
                    pos2(split, tab_bar.bottom()),
                )
            } else {
                Rect::from_x_y_ranges(safe.x_range(), tab_bar.y_range())
            };
            let mini = playing.then(|| {
                let rect = if beside {
                    Rect::from_min_max(
                        pos2(split, tab_bar.top()),
                        pos2(full.right(), tab_bar.top() + TAB_BAR),
                    )
                } else {
                    Rect::from_min_max(
                        pos2(full.left(), tab_bar.top() - MINI),
                        pos2(full.right(), tab_bar.top()),
                    )
                };
                let inner = Rect::from_min_max(
                    pos2(rect.left().max(safe.left()), rect.top()),
                    pos2(safe.right(), rect.bottom()),
                );
                (rect, inner)
            });
            let content_bottom = if keyboard > 0.0 {
                full.bottom() - keyboard
            } else if beside {
                tab_bar.top()
            } else {
                mini.map_or(tab_bar.top(), |(mini, _)| mini.top())
            };
            above_bars = content_bottom;
            let pages = Rect::from_min_max(safe.min, pos2(safe.right(), content_bottom));
            self.phone_pages(ui, pages, &mut actions);
            if keyboard <= 0.0 {
                self.phone_tab_bar(ui, tab_bar, tabs);
            }
            if let Some((mini, inner)) = mini {
                self.phone_mini_player(ui, mini, inner);
                if beside {
                    ui.painter().vline(
                        split,
                        mini.y_range(),
                        egui::Stroke::new(1.0, widgets::divider_color(ui)),
                    );
                }
            }
        }
        let meters = up > 0.0 && self.phone.player_view == PlayerView::Meters;
        if up > 0.0 {
            // Let go of without closing: it settles back.
            if !self.phone.player_dragging && self.phone.player_drag > 0.0 {
                self.phone.player_drag = settle(&ctx, self.phone.player_drag);
            }
            let offset = (1.0 - up) * full.height() + self.phone.player_drag * up;
            // What is behind the player goes dark as it comes up.
            shade(ui, full, 0.4 * (1.0 - offset / full.height()));
            self.phone_player(ui, full, safe, offset, &mut actions);
            above_bars = safe.bottom();
        } else {
            self.phone.player_drag = 0.0;
            self.phone.player_dragging = false;
        }
        if !(self.phone.player_open && self.phone.player_view == PlayerView::Queue)
            && self.phone.queue_selecting
        {
            // Choosing entries of the queue ends with the queue being put away.
            self.phone.queue_selecting = false;
            self.queue_selection.clear();
        }
        if !meters {
            // Needles and columns fall back to rest while nobody looks at them.
            self.meter.suspend();
            self.spectrum.suspend();
        }
        self.phone_toast(&ctx, safe, above_bars);
        self.phone_sheet(&ctx, &mut actions);
        for window in WINDOWS {
            self.phone_window(&ctx, window);
        }
        for action in actions {
            match action {
                Action::Go(nav) => self.phone_open(nav),
                Action::ShowInfo(track) => self.phone.sheet = Some(Sheet::Info(track)),
                other => self.apply(other),
            }
        }
    }

    /// What a command of the menus does on these screens. It comes from a key of a
    /// keyboard (where the phone passes those on), or from the menu bar of a Mac on
    /// which these screens are tried out.
    pub(super) fn phone_request(&mut self, request: UiRequest) {
        let current = self.song_without_selection();
        match request {
            UiRequest::Settings => self.phone_show_settings(None),
            UiRequest::Equalizer => self.phone_show_settings(Some(SettingsPage::Equalizer)),
            UiRequest::UserGuide => self.phone_show_settings(Some(SettingsPage::Guide)),
            // (Not behind a window or a sheet that is open: the keyboard would go to
            // the search field under it, and what is typed with it. See the desktop's.)
            UiRequest::Find if self.phone_shown().covered() => {}
            UiRequest::Find => {
                self.phone.player_open = false;
                self.phone.show_first(Tab::Search);
                self.phone.focus_search = true;
            }
            UiRequest::NewPlaylist => {
                self.phone.player_open = false;
                if self.phone.tab != Tab::Playlists {
                    self.phone.show_tab(Tab::Playlists);
                }
                self.dialog = Some(Dialog::new_playlist(self.s().untitled_playlist, Vec::new()));
            }
            UiRequest::RelinkMissing => {
                self.phone.player_open = false;
                self.open_relink(None);
            }
            UiRequest::Duplicates => {
                self.phone.player_open = false;
                self.open_duplicates(None);
            }
            // (No key chooses songs in a list here: the song that plays.)
            UiRequest::SongCorrect => {
                if let Some(track) = current {
                    self.phone.player_open = false;
                    self.open_correct(vec![track]);
                }
            }
            UiRequest::NewSmartPlaylist => {
                self.phone.player_open = false;
                if self.phone.tab != Tab::Playlists {
                    self.phone.show_tab(Tab::Playlists);
                }
                self.open_smart_editor(None);
            }
            UiRequest::OpenFiles => {
                if crate::platform::COPIES_MUSIC_IN {
                    self.import_music(crate::platform::PickKind::Files);
                } else {
                    self.pick_files();
                }
            }
            UiRequest::AddFolder => {
                if self.storage_access() {
                    self.link_folder();
                } else {
                    self.warn_toast(self.s().phone_storage_missing);
                }
            }
            UiRequest::ImportPlaylist => self.pick_playlist_to_import(),
            UiRequest::GoToCurrent => {
                // (A song of a media server has no row among all songs: the sheet of
                // such a song has no "Show in Songs" either.)
                if let Some(track) = super::player_bar::song_to_show(&self.snapshot, current) {
                    if let Some(state) = self.views.get_mut(&Nav::Songs) {
                        state.query.clear();
                    }
                    self.phone.player_open = false;
                    self.phone.reveal = Some((Nav::Songs, track));
                    self.phone_open(Nav::Songs);
                }
            }
            UiRequest::ToggleQueue => self.phone_toggle_player(PlayerView::Queue),
            UiRequest::ToggleMeter => self.phone_toggle_player(PlayerView::Meters),
            // (A phone has no window to make small.)
            UiRequest::MiniPlayer => {}
            UiRequest::ToggleInfo | UiRequest::SongInfo => {
                if let Some(track) = current {
                    let sheet = Sheet::Info(track);
                    if self.phone.sheet.as_ref() != Some(&sheet) {
                        self.phone.sheet = Some(sheet);
                    } else if self.phone.sheet_leaving.is_none() {
                        self.phone.sheet_leaving = Some((Instant::now(), sheet));
                    }
                }
            }
            UiRequest::ToggleMute => self.toggle_mute(),
            // No key chooses songs in a list here: these are about the song that plays.
            UiRequest::SongToggleFavorite => {
                if let Some(track) = current {
                    let favorite = self.snapshot.get(track).is_some_and(|t| t.favorite);
                    self.apply(Action::SetFavorite(vec![track], !favorite));
                }
            }
            UiRequest::SongShowInFinder => {
                if let Some(track) = current {
                    self.apply(Action::Reveal(track));
                }
            }
            // What these do on a desk (to the playlist that is open, to the songs
            // chosen in a list) is in the sheets of these screens; no key asks for them.
            UiRequest::PlaylistRename
            | UiRequest::PlaylistExport
            | UiRequest::PlaylistDelete
            | UiRequest::SongPlay
            | UiRequest::SongPlayNext
            | UiRequest::SongPlaySimilar
            | UiRequest::SongAddToQueue => {}
        }
    }

    /// Shows the settings tab: its first page, or `page` (put away again if it is the
    /// one that is open, as the same key closes a window on a desk).
    fn phone_show_settings(&mut self, page: Option<SettingsPage>) {
        self.phone.player_open = false;
        if self.phone.tab != Tab::Settings {
            self.phone.show_tab(Tab::Settings);
        }
        let page = page.map(Page::Settings);
        if page.is_some() && self.phone.page() == page.as_ref() {
            self.phone_go_back(0.0);
            return;
        }
        // (The pages that are open make way: not one on which a correction is being
        // edited, which is then what the tab shows, with the reason why.)
        if self.phone_go_first()
            && let Some(page) = page
        {
            self.phone.push(page);
        }
    }

    /// The equalizer's page, on top of the page that asked for it (the button on the
    /// playback settings): on a phone the equalizer is a page of the settings, not a
    /// window over them. Not while a correction is being edited on the page below,
    /// as with the other ways off that page.
    pub(super) fn phone_open_equalizer(&mut self) {
        if self.peq_edit.is_some() {
            self.info_toast(self.s().notice_correction_editing);
            return;
        }
        let page = Page::Settings(SettingsPage::Equalizer);
        if self.phone.page() != Some(&page) {
            self.phone.push(page);
        }
    }

    /// Goes back a page, unless a correction is being edited on it: the listener is
    /// told then, as on a desk, and the page stays (see [`Phone::go_back`]).
    fn phone_go_back(&mut self, from: f32) {
        let editing = self.peq_edit.is_some();
        if !self.phone.go_back(from, editing) {
            self.info_toast(self.s().notice_correction_editing);
        }
    }

    /// Shows the first page of the open tab, with the same exception (see
    /// [`Phone::go_first`]). Whether it is shown.
    fn phone_go_first(&mut self) -> bool {
        let editing = self.peq_edit.is_some();
        let gone = self.phone.go_first(editing);
        if !gone {
            self.info_toast(self.s().notice_correction_editing);
        }
        gone
    }

    /// Opens the player with `view` in the place of the cover; the cover comes back if
    /// that is what it shows already. Nothing without a song.
    fn phone_toggle_player(&mut self, view: PlayerView) {
        if self.player.current.is_none() {
            return;
        }
        if self.phone.player_open && self.phone.player_view == view {
            self.phone.player_view = PlayerView::Cover;
        } else {
            self.phone.player_open = true;
            self.phone.player_view = view;
            if view == PlayerView::Queue {
                self.queue_scroll_forced = true;
            }
        }
        self.phone.lyrics_line = None;
    }

    /// Shows the songs that `query` finds, in the search tab.
    fn phone_show_search(&mut self, query: &str) {
        self.phone.player_open = false;
        self.phone.show_first(Tab::Search);
        self.phone.query = query.to_string();
        self.phone.search_kind = SearchKind::Songs;
    }

    /// One of the windows that lie over these screens, if it is open.
    fn phone_window(&mut self, ctx: &egui::Context, window: Window) {
        match window {
            Window::Dialog => self.dialogs(ctx),
            Window::FolderForm => self.folder_form_window(ctx),
            Window::SmartEditor => self.smart_editor_window(ctx),
            Window::Relink => self.relink_window(ctx),
            Window::Duplicates => self.duplicates_window(ctx),
            Window::Correct => self.correct_window(ctx),
        }
    }

    fn phone_window_open(&self, window: Window) -> bool {
        match window {
            Window::Dialog => self.dialog.is_some(),
            Window::FolderForm => self.folder_form.is_some(),
            Window::SmartEditor => self.smart_editor_open(),
            Window::Relink => self.relink_open(),
            Window::Duplicates => self.duplicates_open(),
            Window::Correct => self.correct_open(),
        }
    }

    /// Puts a window away as its own Cancel or Close does: nothing of it is kept.
    fn phone_window_close(&mut self, window: Window) {
        match window {
            Window::Dialog => self.dialog = None,
            Window::FolderForm => self.folder_form = None,
            Window::SmartEditor => self.smart_editor = None,
            Window::Relink => self.relink = None,
            Window::Duplicates => self.duplicates = None,
            Window::Correct => self.correct = None,
        }
    }

    /// What is open now. (Not what only the UI library knows, a menu of choices and
    /// who has the keyboard: [`Self::phone_back`] asks it for those.)
    fn phone_shown(&self) -> Shown {
        Shown {
            popup: false,
            windows: WINDOWS.map(|window| self.phone_window_open(window)),
            form: self.form_open(),
            sheet: self.phone.sheet.is_some(),
            focused: false,
            player: self.phone.player_open,
            queue_selecting: self.phone.queue_selecting,
            // (Only of the list that is seen: what another one is in the middle of,
            // also one that is gone, is not put away out of sight.)
            selecting: self.phone.sees(self.phone.selecting.as_ref()),
            searching: self.phone.sees(self.phone.searching.as_ref()),
            page: self.phone.page().is_some(),
            first_tab: self.phone.tab == Tab::Library,
        }
    }

    /// The system's Back: what lies topmost goes first (see [`Shown::back`]). On the
    /// first page of the first tab the app itself steps back behind what was there
    /// before, and plays on.
    pub(super) fn phone_back(&mut self, ctx: &egui::Context) {
        let focused = ctx.memory(|memory| memory.focused());
        let shown = Shown {
            popup: egui::Popup::is_any_open(ctx),
            focused: focused.is_some(),
            ..self.phone_shown()
        };
        match shown.back() {
            // (Escape reaches this too, and the UI library closes its menu at that
            // key by itself: closed twice is closed.)
            Back::Popup => egui::Popup::close_all(ctx),
            Back::Window(window) => self.phone_window_close(window),
            Back::Nothing => {
                tracing::warn!("Back: a form is open that the phone screens cannot close");
            }
            Back::Sheet => {
                if let Some(sheet) = self.phone.sheet.clone()
                    && self.phone.sheet_leaving.is_none()
                {
                    self.phone.sheet_leaving = Some((Instant::now(), sheet));
                }
            }
            Back::Keyboard => {
                if let Some(focused) = focused {
                    ctx.memory_mut(|memory| memory.surrender_focus(focused));
                }
            }
            Back::QueueSelection => {
                self.phone.queue_selecting = false;
                self.queue_selection.clear();
            }
            Back::Player => self.phone.player_open = false,
            Back::Selection => self.phone_end_selection(),
            Back::ListSearch => {
                if let Some(nav) = self.phone.searching.take()
                    && let Some(state) = self.views.get_mut(&nav)
                {
                    state.query.clear();
                }
            }
            Back::Page => {
                // Out of the folder that is open on a media server, one at a time; from
                // the list of servers Back leaves the page like any other.
                let in_server = matches!(self.phone.page(), Some(Page::List(Nav::Network)));
                if !(in_server && self.network.up()) {
                    self.phone_go_back(0.0);
                }
            }
            Back::FirstTab => self.phone.show_tab(Tab::Library),
            Back::Leave => crate::platform::window::send_back(),
        }
    }

    /// Shows `nav` as a page above the ones of the tab it belongs to.
    pub(super) fn phone_open(&mut self, nav: Nav) {
        self.phone.player_open = false;
        // A sheet that is up goes back down (rather than vanishing) while the page
        // comes in.
        if let Some(sheet) = self.phone.sheet.clone()
            && self.phone.sheet_leaving.is_none()
        {
            self.phone.sheet_leaving = Some((Instant::now(), sheet));
        }
        if matches!(nav, Nav::Playlist(_) | Nav::Smart(_)) {
            if self.phone.tab != Tab::Playlists {
                self.phone.show_tab(Tab::Playlists);
            }
        } else if self.phone.tab == Tab::Settings || self.phone.tab == Tab::Playlists {
            self.phone.show_tab(Tab::Library);
        }
        self.phone.push(Page::List(nav.clone()));
        self.nav = nav.clone();
        self.phone.seen_nav = nav;
    }

    /// Follows what the rest of the app did to `nav` (a playlist was made or imported:
    /// it is shown; one was deleted: its page goes).
    fn phone_follow_nav(&mut self) {
        // (Every frame: the few pages of the stacks are looked up in the lists as they
        // are, nothing is made anew.)
        let (playlists, smart) = (&self.playlists, &self.settings.smart_playlists);
        self.phone.keep_lists(|nav| match nav {
            Nav::Playlist(id) => playlists.iter().any(|p| p.id == *id),
            Nav::Smart(name) => smart.iter().any(|p| p.name == *name),
            _ => true,
        });
        if self.nav == self.phone.seen_nav {
            return;
        }
        let nav = self.nav.clone();
        self.phone.seen_nav = nav.clone();
        // "All songs" is where the desk goes when the open view is gone: here that
        // page has gone already.
        if nav != Nav::Songs {
            self.phone_open(nav);
        }
    }

    /// The info sheet of `track` is up (and not on its way down).
    pub(super) fn phone_shows_info_of(&self, track: TrackId) -> bool {
        self.phone.sheet == Some(Sheet::Info(track)) && self.phone.sheet_leaving.is_none()
    }

    /// The song that plays went from `from` to `to`: the info sheet of the song that
    /// played shows the one that plays now (see `follow_playback`). Not one that is on
    /// its way down: asked for another song, it would come back up.
    pub(super) fn phone_follow_playback(&mut self, from: TrackId, to: TrackId) {
        if self.phone_shows_info_of(from) {
            self.phone.sheet = Some(Sheet::Info(to));
        }
    }

    // ----- pages ------------------------------------------------------------------------

    /// The pages of the open tab in `area`: the open one, and while it slides in or out
    /// (or is pulled back with a finger) the other one beside it.
    fn phone_pages(&mut self, ui: &mut Ui, area: Rect, actions: &mut Vec<Action>) {
        let ctx = ui.ctx().clone();
        let tab = self.phone.tab_index();
        let depth = self.phone.stacks[tab].len();
        let page = self.phone.page().cloned();
        let width = area.width();
        // Pulled back and let go without going back: it settles where it was.
        if !self.phone.back_dragging && self.phone.back_drag > 0.0 {
            self.phone.back_drag = settle(&ctx, self.phone.back_drag);
        }
        // Where a page change that is under way has come to.
        let mut moving: Option<(Option<Page>, bool, f32)> = None;
        if let Some(transition) = &self.phone.transition {
            let time = transition.started.elapsed().as_secs_f32() / TRANSITION;
            if time >= 1.0 {
                self.phone.transition = None;
            } else {
                let t = transition.from + (1.0 - transition.from) * ease_out(time);
                moving = Some((transition.other.clone(), transition.forward, t));
                ctx.request_repaint();
            }
        }
        // The page underneath is a third of the way to the side and a little darker.
        let under = |t: f32| area.translate(vec2(-0.3 * width * t, 0.0));
        let ground = Rect::from_min_max(pos2(area.left(), ctx.viewport_rect().top()), area.max);
        match moving {
            Some((other, true, t)) => {
                self.phone_page(
                    ui,
                    (tab, depth.saturating_sub(1)),
                    &other,
                    under(t),
                    area,
                    actions,
                );
                shade(ui, ground, 0.12 * t);
                let over = area.translate(vec2(width * (1.0 - t), 0.0));
                self.phone_page(ui, (tab, depth), &page, over, area, actions);
            }
            Some((other, false, t)) => {
                self.phone_page(ui, (tab, depth), &page, under(1.0 - t), area, actions);
                shade(ui, ground, 0.12 * (1.0 - t));
                let over = area.translate(vec2(width * t, 0.0));
                self.phone_page(ui, (tab, depth + 1), &other, over, area, actions);
            }
            None if self.phone.back_drag > 0.0 && depth > 0 => {
                let t = (self.phone.back_drag / width).clamp(0.0, 1.0);
                let beneath = depth
                    .checked_sub(2)
                    .and_then(|index| self.phone.stacks[tab].get(index))
                    .cloned();
                self.phone_page(
                    ui,
                    (tab, depth - 1),
                    &beneath,
                    under(1.0 - t),
                    area,
                    actions,
                );
                shade(ui, ground, 0.12 * (1.0 - t));
                let over = area.translate(vec2(self.phone.back_drag, 0.0));
                self.phone_page(ui, (tab, depth), &page, over, area, actions);
            }
            None => self.phone_page(ui, (tab, depth), &page, area, area, actions),
        }

        // A finger pulling from the left edge takes the page back with it. This is read
        // from the pointer itself: a widget over the page would keep taps from what is
        // under it, and one below it would lose the pull to the list.
        let depth = self.phone.stacks[tab].len();
        let free = depth > 0
            && self.phone.transition.is_none()
            && self.phone.sheet.is_none()
            && !self.phone.player_open
            && self.dialog.is_none()
            && !self.form_open();
        let (origin, at, down, speed) = ui.input(|i| {
            (
                i.pointer.press_origin(),
                i.pointer.latest_pos(),
                i.pointer.primary_down(),
                i.pointer.velocity().x,
            )
        });
        if !free {
            self.phone.back_dragging = false;
            self.phone.back_drag = 0.0;
        } else if down {
            if let (Some(origin), Some(at)) = (origin, at) {
                let pulled = at - origin;
                let from_edge = origin.x <= area.left() + 24.0 && area.contains(origin);
                if !self.phone.back_dragging
                    && from_edge
                    && pulled.x > 10.0
                    && pulled.x > pulled.y.abs()
                {
                    self.phone.back_dragging = true;
                }
                if self.phone.back_dragging {
                    self.phone.back_drag = pulled.x.clamp(0.0, width);
                    ctx.request_repaint();
                }
            }
        } else if self.phone.back_dragging {
            self.phone.back_dragging = false;
            // (A finger the system took did not pull the page back: on Android the
            // system goes back itself when it took the pull from the edge.)
            if !self.touch_taken && (self.phone.back_drag > width * 0.33 || speed > 500.0) {
                let from = self.phone.back_drag / width;
                self.phone_go_back(from);
            }
        }
    }

    /// One page, drawn in `area` (which may be partly off the screen while the page
    /// slides) and cut off at `clip`. `place` is the tab and how deep in its stack the
    /// page is: what the page keeps (how far a list is scrolled) is kept under that, so
    /// it is the same whether the page is the open one or the one beside it.
    fn phone_page(
        &mut self,
        ui: &mut Ui,
        place: (usize, usize),
        page: &Option<Page>,
        area: Rect,
        clip: Rect,
        actions: &mut Vec<Action>,
    ) {
        let s = self.s();
        let mut page_ui = ui.new_child(
            UiBuilder::new()
                .id_salt(("phone-page", place.0, place.1))
                .max_rect(area),
        );
        page_ui.set_clip_rect(area.intersect(clip));
        let ui = &mut page_ui;
        // The page's ground reaches up behind the status bar.
        let top = ui.ctx().viewport_rect().top();
        let ground = Rect::from_min_max(pos2(area.left(), top), area.max);
        let ground_clip = Rect::from_min_max(pos2(clip.left(), top), clip.max);
        let painter = ui.painter_at(ground_clip);
        painter.rect_filled(ground, 0.0, ui.visuals().panel_fill);
        if area.left() > clip.left() + 0.5 {
            // The edge of a page that lies over another: a soft shadow to its left.
            for step in 0..6 {
                let x = area.left() - step as f32 * 3.0;
                painter.rect_filled(
                    Rect::from_min_max(pos2(x - 3.0, top), pos2(x, area.bottom())),
                    0.0,
                    Color32::from_black_alpha(14_u8.saturating_sub(step * 2)),
                );
            }
        }
        let header = Rect::from_min_max(area.min, pos2(area.right(), area.top() + HEADER));
        let content = Rect::from_min_max(pos2(area.left(), header.bottom()), area.max);
        let title: String = match &page {
            None => match self.phone.tab {
                Tab::Library => s.phone_library.into(),
                Tab::Search => s.search_label.into(),
                Tab::Playlists => s.playlists.into(),
                Tab::Settings => s.settings.into(),
            },
            Some(Page::List(nav)) => self.phone_nav_title(nav),
            Some(Page::Settings(page)) => match page {
                SettingsPage::Library => s.phone_library,
                SettingsPage::Playback => s.settings_playback,
                SettingsPage::Equalizer => s.equalizer,
                SettingsPage::General => s.settings_general,
                SettingsPage::Shortcuts => s.settings_shortcuts,
                SettingsPage::Guide => s.menu_user_guide,
                SettingsPage::About => s.settings_about,
            }
            .into(),
        };

        // The bar at the top: the way back, where one is, and what can be done here.
        let mut left = header.left() + SIDE;
        if page.is_some() {
            let back = Rect::from_min_size(
                pos2(header.left() + 4.0, header.center().y - TOUCH / 2.0),
                egui::Vec2::splat(TOUCH),
            );
            let response = ui.interact(back, ui.scope_id().with("phone-back"), Sense::click());
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, s.back));
            icons::paint(
                ui.painter(),
                Rect::from_center_size(back.center(), egui::Vec2::splat(22.0)),
                Icon::Back,
                theme::accent(ui.visuals().dark_mode),
            );
            if response.clicked() {
                // On a media server: out of the folder that is open, one at a time
                // (as the system's Back does), and out of the page from the list of
                // servers.
                let in_server = matches!(page, Some(Page::List(Nav::Network)));
                if !(in_server && self.network.up()) {
                    self.phone_go_back(0.0);
                }
                return;
            }
            left = back.right();
        }
        let mut right = header.right() - 4.0;
        // A list can be searched where it is, as the search field of a desk does for
        // the view that is open.
        let searchable = match &page {
            Some(Page::List(nav)) => edit::searchable(nav).then_some(nav),
            _ => None,
        };
        let more: Option<Sheet> = match &page {
            Some(Page::List(Nav::Playlist(id))) => Some(Sheet::Playlist(*id)),
            Some(Page::List(Nav::Smart(name))) => Some(Sheet::Smart(name.clone())),
            Some(Page::List(Nav::Album(key))) => Some(Sheet::Album(*key)),
            // (What holding the artist or genre in its list offers, on its own page
            // too: a screen reader cannot hold.)
            Some(Page::List(Nav::Artist(name))) => Some(Sheet::Artist(name.clone())),
            Some(Page::List(Nav::Genre(name))) => Some(Sheet::Name(NameKind::Genre, name.clone())),
            Some(Page::List(Nav::Composer(name))) => {
                Some(Sheet::Name(NameKind::Composer, name.clone()))
            }
            _ => None,
        };
        if let Some(sheet) = more {
            let button = Rect::from_min_size(
                pos2(right - TOUCH, header.center().y - TOUCH / 2.0),
                egui::Vec2::splat(TOUCH),
            );
            let response = ui.interact(
                button,
                ui.scope_id().with("phone-page-more"),
                Sense::click(),
            );
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, s.phone_more));
            icons::paint(
                ui.painter(),
                Rect::from_center_size(button.center(), egui::Vec2::splat(22.0)),
                Icon::More,
                theme::accent(ui.visuals().dark_mode),
            );
            if response.clicked() {
                self.phone.sheet = Some(sheet);
            }
            right = button.left();
        } else if page.is_none() && self.phone.tab == Tab::Playlists {
            let button = Rect::from_min_size(
                pos2(right - TOUCH, header.center().y - TOUCH / 2.0),
                egui::Vec2::splat(TOUCH),
            );
            let response = ui.interact(
                button,
                ui.scope_id().with("phone-new-playlist"),
                Sense::click(),
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, true, s.new_playlist)
            });
            icons::paint(
                ui.painter(),
                Rect::from_center_size(button.center(), egui::Vec2::splat(22.0)),
                Icon::Plus,
                theme::accent(ui.visuals().dark_mode),
            );
            if response.clicked() {
                self.dialog = Some(Dialog::new_playlist(s.untitled_playlist, Vec::new()));
            }
            right = button.left();
            // Beside it: a new smart playlist, made in its editor.
            let button = Rect::from_min_size(
                pos2(right - TOUCH, header.center().y - TOUCH / 2.0),
                egui::Vec2::splat(TOUCH),
            );
            let response = ui.interact(
                button,
                ui.scope_id().with("phone-new-smart"),
                Sense::click(),
            );
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, s.smart_new));
            icons::paint(
                ui.painter(),
                Rect::from_center_size(button.center(), egui::Vec2::splat(22.0)),
                Icon::Search,
                theme::accent(ui.visuals().dark_mode),
            );
            if response.clicked() {
                self.open_smart_editor(None);
            }
            right = button.left();
        }
        if let Some(nav) = searchable {
            let centre = pos2(right - TOUCH / 2.0, header.center().y);
            let on = self.phone.searching.as_ref() == Some(nav);
            let color = if on {
                ui.visuals().strong_text_color()
            } else {
                theme::accent(ui.visuals().dark_mode)
            };
            if bar_button(
                ui,
                "phone-page-search",
                centre,
                Icon::Search,
                s.phone_search_here,
                color,
            ) {
                if on {
                    // Put away, and with it what it was looking for.
                    self.phone.searching = None;
                    if let Some(state) = self.views.get_mut(nav) {
                        state.query.clear();
                    }
                } else {
                    self.phone.searching = Some(nav.clone());
                    self.phone.focus_list_search = true;
                }
            }
            right -= TOUCH;
        }
        let size = if page.is_none() { 26.0 } else { 18.0 };
        let title_rect =
            Rect::from_min_max(pos2(left, header.top()), pos2(right - 4.0, header.bottom()));
        let mut title_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(title_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        title_ui.add(
            egui::Label::new(
                RichText::new(title)
                    .font(theme::semibold(size))
                    .color(ui.visuals().strong_text_color()),
            )
            .truncate(),
        );

        let mut body = ui.new_child(
            UiBuilder::new()
                .id_salt("phone-body")
                .max_rect(content)
                .layout(Layout::top_down(Align::Min)),
        );
        body.set_clip_rect(content.intersect(clip));
        if let Some(nav) = searchable {
            self.phone_list_search(&mut body, nav);
        }
        match page.clone() {
            None => match self.phone.tab {
                Tab::Library => self.phone_library(&mut body, actions),
                Tab::Search => self.phone_search(&mut body, actions),
                Tab::Playlists => self.phone_playlists(&mut body, actions),
                Tab::Settings => self.phone_settings(&mut body),
            },
            Some(Page::List(nav)) => self.phone_list(&mut body, &nav, actions),
            Some(Page::Settings(page)) => self.phone_settings_page(&mut body, page),
        }
    }

    fn phone_nav_title(&self, nav: &Nav) -> String {
        let s = self.s();
        match nav {
            Nav::Songs => s.phone_songs.into(),
            Nav::Albums => s.albums.into(),
            Nav::Artists => s.artists.into(),
            Nav::Genres => s.genres.into(),
            Nav::Composers => s.composers.into(),
            Nav::Favorites => s.favorites.into(),
            Nav::Recent => s.recently_played.into(),
            Nav::Stats => s.stats.into(),
            // The folder that is open on a media server, if one is.
            Nav::Network => self
                .network
                .place()
                .map_or_else(|| s.network.into(), |(here, _)| here),
            Nav::Album(key) => self
                .snapshot
                .album_index(*key)
                .and_then(|i| self.snapshot.albums().get(i as usize))
                .map(|album| lists::album_title(album, &self.snapshot, s.unknown_album))
                .unwrap_or(s.unknown_album)
                .to_string(),
            // (Under the name the library shows the artist by, as on a desk.)
            Nav::Artist(name) => match artist_shown(&self.snapshot, name) {
                "" => s.unknown_artist.into(),
                shown => shown.into(),
            },
            Nav::Genre(name) | Nav::Composer(name) | Nav::Smart(name) => name.clone(),
            Nav::Playlist(id) => self
                .playlists
                .iter()
                .find(|p| p.id == *id)
                .map(|p| p.name.clone())
                .unwrap_or_default(),
            Nav::Folder(folder) => folder.file_name().map_or_else(
                || s.folders.to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
        }
    }

    /// The first page of the library tab: the ways into the library.
    fn phone_library(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let s = self.s();
        let scan = self.core.library.scan_status();
        if self.snapshot.is_empty() && !scan.running {
            self.phone_empty_library(ui);
            return;
        }
        // The folder view starts in the music folder itself when there is only one.
        let roots = self.core.library.roots();
        let folders = match roots.as_slice() {
            [only] => Nav::Folder(only.path.clone()),
            _ => Nav::Folder(std::path::PathBuf::new()),
        };
        // Counted once for each state of the library, not in every frame.
        let generation = self.lib_generation;
        let favorites = match self.phone.favorites {
            Some((counted_for, count)) if counted_for == generation => count,
            _ => {
                let count = self.snapshot.tracks.iter().filter(|t| t.favorite).count();
                self.phone.favorites = Some((generation, count));
                count
            }
        };
        let entries: [(Icon, &str, Option<usize>, Nav); 10] = [
            (
                Icon::Note,
                s.phone_songs,
                Some(self.snapshot.len()),
                Nav::Songs,
            ),
            (
                Icon::Album,
                s.albums,
                Some(self.snapshot.albums().len()),
                Nav::Albums,
            ),
            (
                Icon::Person,
                s.artists,
                Some(self.snapshot.artists().len()),
                Nav::Artists,
            ),
            (Icon::Tag, s.genres, None, Nav::Genres),
            (Icon::Pen, s.composers, None, Nav::Composers),
            (Icon::Heart, s.favorites, Some(favorites), Nav::Favorites),
            (Icon::Clock, s.recently_played, None, Nav::Recent),
            (Icon::Folder, s.folders, None, folders),
            (Icon::Meter, s.stats, None, Nav::Stats),
            (Icon::Network, s.network, None, Nav::Network),
        ];
        // What was pinned comes first, as at the top of the sidebar on a desk.
        let pins: Vec<(Pin, Icon, String)> = self
            .live_pins()
            .into_iter()
            .filter_map(|pin| {
                let (icon, name) = self.pin_target(&pin)?;
                Some((pin, icon, name))
            })
            .collect();
        egui::ScrollArea::vertical()
            .id_salt("phone-library")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if !pins.is_empty() {
                    small_heading(ui, s.pinned);
                    virtual_rows(ui, "pins", pins.len(), MENU_ROW, |ui, index| {
                        let (pin, icon, name) = &pins[index];
                        let rect = ui.max_rect();
                        let tapped = self.phone_menu_row(ui, *icon, name, None, true);
                        // A long press offers what can be done with it (unpinning too).
                        let pressed = ui
                            .interact(rect, ui.scope_id().with("menu"), Sense::click())
                            .long_touched();
                        if pressed {
                            self.phone.sheet = Some(pin_sheet(pin));
                        } else if tapped {
                            actions.push(Action::Go(super::pin_nav(pin)));
                        }
                    });
                    ui.add_space(14.0);
                }
                virtual_rows(ui, "library", entries.len(), MENU_ROW, |ui, index| {
                    let (icon, label, count, nav) = &entries[index];
                    let count = count.map(crate::i18n::group_digits);
                    if self.phone_menu_row(ui, *icon, label, count.as_deref(), true) {
                        actions.push(Action::Go(nav.clone()));
                    }
                });
                if scan.running {
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.add_space(SIDE);
                        widgets::working(ui, 16.0);
                        ui.label(
                            RichText::new(self.lang.scan_progress(scan.files_found))
                                .font(font(14.0))
                                .color(theme::dim(ui)),
                        );
                    });
                }
            });
    }

    /// A row with an icon, a word, a number at the right, and an arrow if it leads on.
    fn phone_menu_row(
        &self,
        ui: &mut Ui,
        icon: Icon,
        label: &str,
        detail: Option<&str>,
        leads_on: bool,
    ) -> bool {
        let rect = ui.max_rect();
        let response = row_response(ui, "menu");
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        let dark = ui.visuals().dark_mode;
        icons::paint(
            ui.painter(),
            Rect::from_center_size(
                pos2(rect.left() + SIDE + 12.0, rect.center().y),
                egui::Vec2::splat(22.0),
            ),
            icon,
            theme::accent(dark),
        );
        let mut right = rect.right() - SIDE;
        if leads_on {
            icons::paint(
                ui.painter(),
                Rect::from_center_size(pos2(right - 6.0, rect.center().y), egui::Vec2::splat(14.0)),
                Icon::Forward,
                ui.visuals().weak_text_color(),
            );
            right -= 22.0;
        }
        if let Some(detail) = detail {
            let galley = ui.painter().layout_no_wrap(
                detail.to_string(),
                font(15.0),
                ui.visuals().weak_text_color(),
            );
            right -= galley.size().x;
            ui.painter().galley(
                pos2(right, rect.center().y - galley.size().y / 2.0),
                galley,
                ui.visuals().weak_text_color(),
            );
            right -= 8.0;
        }
        let text = Rect::from_min_max(
            pos2(rect.left() + SIDE + 40.0, rect.top()),
            pos2(right, rect.bottom()),
        );
        two_lines(
            ui,
            text,
            RichText::new(label)
                .font(font(17.0))
                .color(ui.visuals().strong_text_color()),
            None,
        );
        row_line(ui, rect.left() + SIDE + 40.0);
        response.clicked()
    }

    /// Nothing in the library: where music goes and how it gets there.
    /// Whether music folders can be read. Where that takes a right of the system's
    /// (Android), it is asked again about once a second while a page shows it: the
    /// user gives the right in the system's settings and comes back.
    fn storage_access(&mut self) -> bool {
        if !crate::platform::STORAGE_NEEDS_ACCESS {
            return true;
        }
        match self.phone.storage_access {
            Some((asked, access)) if asked.elapsed() < Duration::from_secs(1) => access,
            _ => {
                let access = crate::platform::files::has_storage_access();
                self.phone.storage_access = Some((Instant::now(), access));
                access
            }
        }
    }

    fn phone_empty_library(&mut self, ui: &mut Ui) {
        let s = self.s();
        // Where a folder is copied into the app's own (an iPhone) music is imported;
        // elsewhere folders are added and read where they are.
        let copies = crate::platform::COPIES_MUSIC_IN;
        let access = self.storage_access();
        let mut import_files = false;
        let mut import_folder = false;
        let mut add_folder = false;
        let mut allow = false;
        let mut rescan = false;
        let mut network = false;
        let mut samples = false;
        let has_samples = crate::platform::files::sample_music().is_some();
        egui::ScrollArea::vertical()
            .id_salt("phone-empty")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() * 0.10).max(16.0));
                    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(64.0), Sense::hover());
                    icons::paint(
                        ui.painter(),
                        rect,
                        Icon::Note,
                        theme::accent(ui.visuals().dark_mode),
                    );
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(s.phone_empty_title)
                            .font(theme::semibold(22.0))
                            .color(ui.visuals().strong_text_color()),
                    );
                    ui.add_space(6.0);
                    let width = (ui.available_width() - 2.0 * 28.0).max(120.0);
                    ui.allocate_ui(vec2(width, 0.0), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(if copies {
                                    s.phone_empty_body
                                } else if access {
                                    s.phone_empty_body_folders
                                } else {
                                    s.phone_storage_needed
                                })
                                .font(font(15.0))
                                .color(theme::dim(ui)),
                            )
                            .wrap()
                            .halign(Align::Center),
                        );
                    });
                    ui.add_space(22.0);
                    let width = (ui.available_width() - 2.0 * 28.0).clamp(160.0, 320.0);
                    if copies {
                        import_files =
                            pill_button(ui, Icon::Plus, s.phone_import_files, width, true)
                                .clicked();
                        ui.add_space(10.0);
                        import_folder =
                            pill_button(ui, Icon::Folder, s.phone_import_folder, width, false)
                                .clicked();
                    } else if access {
                        add_folder = pill_button(ui, Icon::Folder, s.phone_add_folder, width, true)
                            .clicked();
                    } else {
                        allow = pill_button(ui, Icon::Check, s.phone_storage_allow, width, true)
                            .clicked();
                    }
                    ui.add_space(10.0);
                    rescan = pill_button(ui, Icon::Repeat, s.rescan, width, false).clicked();
                    // Music need not be on the phone: a media server of the network
                    // has it too, and this page is all there is of the library tab
                    // while the library is empty.
                    ui.add_space(10.0);
                    network =
                        pill_button(ui, Icon::Network, s.network_open, width, false).clicked();
                    // Someone with no music on the phone yet can try the app with the
                    // sample music that comes with it (made-up songs).
                    if has_samples {
                        ui.add_space(24.0);
                        samples = pill_button(ui, Icon::Note, s.phone_sample_music, width, false)
                            .clicked();
                        ui.add_space(6.0);
                        ui.allocate_ui(vec2(width, 0.0), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(s.phone_sample_note)
                                        .font(font(13.0))
                                        .color(theme::dim(ui)),
                                )
                                .wrap()
                                .halign(Align::Center),
                            );
                        });
                        ui.add_space(16.0);
                    }
                });
            });
        if samples {
            self.add_sample_music();
        }
        if network {
            self.phone.push(Page::List(Nav::Network));
        }
        if add_folder {
            self.link_folder();
        }
        if allow {
            crate::platform::files::ask_storage_access();
        }
        if import_files {
            self.import_music(crate::platform::PickKind::Files);
        }
        if import_folder {
            self.import_music(crate::platform::PickKind::Folder);
        }
        if rescan {
            self.announce_scan = true;
            self.core.library.rescan();
        }
    }

    /// A view of the library.
    fn phone_list(&mut self, ui: &mut Ui, nav: &Nav, actions: &mut Vec<Action>) {
        self.nav = nav.clone();
        self.phone.seen_nav = nav.clone();
        self.ensure_rows(nav);
        let rows = self
            .views
            .get_mut(nav)
            .map(|state| std::mem::take(&mut state.rows))
            .unwrap_or_default();
        // A list searched or sorted anew is shown from its top (see `ensure_rows`).
        let from_top = self.views.get_mut(nav).is_some_and(|state| {
            let asked = state.scroll_to == Some(0);
            if asked {
                state.scroll_to = None;
            }
            asked
        });
        match nav {
            Nav::Stats => {
                // The view scrolls by itself; here it only gets the page's margins.
                let inside = ui.max_rect().shrink2(vec2(SIDE - 4.0, 0.0));
                let mut stats_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("phone-stats")
                        .max_rect(inside)
                        .layout(Layout::top_down(Align::Min)),
                );
                self.stats_view(&mut stats_ui, actions);
            }
            Nav::Network => {
                let inside = ui.max_rect().shrink2(vec2(SIDE - 4.0, 0.0));
                let mut network_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("phone-network")
                        .max_rect(inside)
                        .layout(Layout::top_down(Align::Min)),
                );
                self.network_view(&mut network_ui, actions);
            }
            Nav::Albums | Nav::Artist(_) => {
                list_area(nav, from_top).auto_shrink(false).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if rows.is_empty() {
                        let searched = self
                            .views
                            .get(nav)
                            .is_some_and(|state| !state.query.trim().is_empty());
                        self.empty_list_message(ui, nav, searched);
                    }
                    self.phone_album_grid(ui, &rows, actions);
                });
            }
            Nav::Artists => {
                list_area(nav, from_top).auto_shrink(false).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if rows.is_empty() {
                        let searched = self
                            .views
                            .get(nav)
                            .is_some_and(|state| !state.query.trim().is_empty());
                        self.empty_list_message(ui, nav, searched);
                    }
                    self.phone_artist_rows(ui, &rows, actions);
                });
            }
            Nav::Genres | Nav::Composers => {
                let kind = nav.lists_names().unwrap_or(NameKind::Genre);
                list_area(nav, from_top).auto_shrink(false).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if rows.is_empty() {
                        let searched = self
                            .views
                            .get(nav)
                            .is_some_and(|state| !state.query.trim().is_empty());
                        self.empty_list_message(ui, nav, searched);
                    }
                    virtual_rows(ui, "names", rows.len(), MENU_ROW, |ui, index| {
                        let Some(entry) = self.names.of(kind).get(rows[index].idx as usize) else {
                            return;
                        };
                        let count = self.lang.song_count(entry.songs);
                        let name = entry.name.clone();
                        let rect = ui.max_rect();
                        let tapped =
                            self.phone_menu_row(ui, kind.icon(), &name, Some(&count), true);
                        let pressed = ui
                            .interact(rect, ui.scope_id().with("menu"), Sense::click())
                            .long_touched();
                        if pressed {
                            self.phone.sheet = Some(Sheet::Name(kind, name));
                        } else if tapped {
                            actions.push(Action::Go(kind.nav_of(name)));
                        }
                    });
                });
            }
            _ => {
                let mut area = list_area(nav, from_top).auto_shrink(false);
                // A song that was asked for is brought into view once, with a row or
                // two before it (what is above the rows is about as tall as that).
                if self.phone.reveal.as_ref().is_some_and(|(of, _)| of == nav)
                    && let Some((_, wanted)) = self.phone.reveal.take()
                    && let Some(index) = rows.iter().position(|row| {
                        self.snapshot
                            .tracks
                            .get(row.idx as usize)
                            .is_some_and(|track| track.id == wanted)
                    })
                {
                    area = area.vertical_scroll_offset(index as f32 * ROW);
                }
                area.show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    self.phone_list_head(ui, nav, &rows, actions);
                    self.phone_track_rows(ui, nav, &rows, actions);
                    ui.add_space(12.0);
                });
            }
        }
        if let Some(state) = self.views.get_mut(nav) {
            state.rows = rows;
        }
    }

    /// What is above the songs of a list: the album, the folders inside a folder, the
    /// choice of a "listen again" list, and the buttons that start playing.
    fn phone_list_head(&mut self, ui: &mut Ui, nav: &Nav, rows: &[Row], actions: &mut Vec<Action>) {
        let s = self.s();
        match nav {
            Nav::Album(key) => self.phone_album_head(ui, *key),
            Nav::Recent => {
                ui.add_space(6.0);
                egui::ScrollArea::horizontal()
                    .id_salt("phone-rediscover")
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add_space(SIDE);
                            widgets::segmented(
                                ui,
                                "phone-rediscover",
                                &mut self.rediscover,
                                &[
                                    (Rediscover::Played, s.rediscover_played),
                                    (Rediscover::Added, s.rediscover_added),
                                    (Rediscover::MostPlayed, s.rediscover_most),
                                    (Rediscover::Forgotten, s.rediscover_forgotten),
                                ],
                            );
                            ui.add_space(SIDE);
                        });
                    });
                ui.add_space(8.0);
            }
            Nav::Folder(folder) => {
                let entries = self.folder_entries_of(folder);
                virtual_rows(ui, "folders", entries.len(), MENU_ROW, |ui, index| {
                    let entry = &entries[index];
                    let count = self.lang.song_count(entry.songs);
                    if self.phone_menu_row(ui, Icon::Folder, &entry.name, Some(&count), true) {
                        actions.push(Action::Go(Nav::Folder(entry.path.clone())));
                    }
                });
            }
            _ => {}
        }
        if rows.is_empty() {
            let folders_inside = match nav {
                Nav::Folder(folder) => !self.folder_entries_of(folder).is_empty(),
                _ => false,
            };
            if !folders_inside {
                let searched = self
                    .views
                    .get(nav)
                    .is_some_and(|state| !state.query.trim().is_empty());
                self.empty_list_message(ui, nav, searched);
            }
            return;
        }
        // Play, and play in a shuffled order; while songs are being chosen, what to do
        // with those instead.
        ui.add_space(10.0);
        let mut play = false;
        let mut shuffle = false;
        if self.phone.selecting.as_ref() == Some(nav) {
            self.phone_selection_bar(ui, nav, rows);
        } else {
            ui.horizontal(|ui| {
                ui.add_space(SIDE);
                let width = (ui.available_width() - SIDE - 10.0) / 2.0;
                ui.spacing_mut().item_spacing.x = 10.0;
                play = pill_button(ui, Icon::Play, s.play, width, true).clicked();
                shuffle = pill_button(ui, Icon::Shuffle, s.shuffle, width, false).clicked();
            });
        }
        self.phone_list_tools(ui, nav, rows);
        if play || shuffle {
            let tracks: Vec<TrackId> = rows
                .iter()
                .map(|row| self.snapshot.tracks[row.idx as usize].id)
                .collect();
            let start = if shuffle {
                fastrand::usize(..tracks.len())
            } else {
                0
            };
            self.core.player.send(Command::SetShuffle(shuffle));
            actions.push(Action::PlayTracks(tracks, start));
        }
    }

    /// The top of an album's page: its cover and what it is.
    fn phone_album_head(&mut self, ui: &mut Ui, key: u64) {
        let s = self.s();
        let Some(album) = self
            .snapshot
            .album_index(key)
            .and_then(|i| self.snapshot.albums().get(i as usize))
            .cloned()
        else {
            return;
        };
        let title = lists::album_title(&album, &self.snapshot, s.unknown_album).to_string();
        let side = (ui.available_width() * 0.56).clamp(140.0, 280.0);
        let mut correct = None;
        ui.add_space(8.0);
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(side), Sense::hover());
            let texture = self.art.get(album.art_id.as_deref(), true);
            widgets::art_whole(ui, rect, texture, 12.0);
            ui.add_space(12.0);
            let width = ui.available_width() - 2.0 * SIDE;
            ui.allocate_ui(vec2(width, 0.0), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(title)
                            .font(theme::semibold(20.0))
                            .color(ui.visuals().strong_text_color()),
                    )
                    .wrap()
                    .halign(Align::Center),
                );
                let artist = if album.artist.is_empty() {
                    s.unknown_artist
                } else {
                    &album.artist
                };
                let line = match album.year {
                    Some(year) => format!("{artist} · {year}"),
                    None => artist.to_string(),
                };
                ui.add(
                    egui::Label::new(RichText::new(line).font(font(15.0)).color(theme::dim(ui)))
                        .wrap()
                        .halign(Align::Center),
                );
            });
            ui.add_space(4.0);
            if ui.button(s.menu_correct).clicked() {
                let tracks: Vec<TrackId> = album
                    .tracks
                    .iter()
                    .filter_map(|&i| self.snapshot.tracks.get(i as usize).map(|t| t.id))
                    .collect();
                correct = Some(tracks);
            }
        });
        if let Some(tracks) = correct {
            self.open_correct(tracks);
        }
    }

    /// The song rows of a list.
    fn phone_track_rows(
        &mut self,
        ui: &mut Ui,
        nav: &Nav,
        rows: &[Row],
        actions: &mut Vec<Action>,
    ) {
        let s = self.s();
        let playing = self.player.current.map(|c| c.track_id);
        let in_album = matches!(nav, Nav::Album(_));
        let playlist = match nav {
            Nav::Playlist(id) => Some(*id),
            _ => None,
        };
        let snapshot = self.snapshot.clone();
        // While songs are being chosen a tap chooses, and the rows offer nothing else.
        let mut chosen = (self.phone.selecting.as_ref() == Some(nav)).then(|| {
            self.views
                .get_mut(nav)
                .map(|state| std::mem::take(&mut state.selection))
                .unwrap_or_default()
        });
        // The songs of a playlist are in the order they were put in: a row can be
        // carried to another place (not while another order is shown).
        let reorderable = playlist.is_some()
            && chosen.is_none()
            && self
                .views
                .get(nav)
                .is_none_or(|state| state.sort.is_none() && state.query.is_empty());
        let all_rows = virtual_rows(ui, "songs", rows.len(), ROW, |ui, index| {
            let row = rows[index];
            let Some(track) = snapshot.tracks.get(row.idx as usize) else {
                return;
            };
            let rect = ui.max_rect();
            let response = row_response(ui, "song");
            // (While songs are being chosen a tap chooses the row or lets it go: taken
            // first, so that what is told and drawn of the row is what the tap made
            // of it.)
            if let Some(chosen) = &mut chosen
                && response.clicked()
                && !chosen.remove(&row.key)
            {
                chosen.insert(row.key);
            }
            let is_chosen = chosen.as_ref().map(|chosen| chosen.contains(&row.key));
            song_row_info(&response, &track.title, is_chosen);
            let dark = ui.visuals().dark_mode;
            if playlist.is_some_and(|id| self.phone.is_carried(ReorderList::Playlist(id), row.key))
            {
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    theme::accent(dark).gamma_multiply(if dark { 0.20 } else { 0.12 }),
                );
            }
            let is_playing = playing == Some(track.id);
            let mut left = rect.left() + SIDE;
            if let Some(is_chosen) = is_chosen {
                choice_circle(ui, pos2(left + 12.0, rect.center().y), is_chosen);
                left += 36.0;
            }
            if in_album {
                // The place on the album instead of the cover they all share.
                let number = track.track_no.map(|n| n.to_string()).unwrap_or_default();
                let color = if is_playing {
                    theme::accent(dark)
                } else {
                    ui.visuals().weak_text_color()
                };
                ui.painter().text(
                    pos2(left + 14.0, rect.center().y),
                    Align2::CENTER_CENTER,
                    number,
                    font(15.0),
                    color,
                );
                left += 36.0;
            } else {
                let art = Rect::from_min_size(
                    pos2(left, rect.center().y - 23.0),
                    egui::Vec2::splat(46.0),
                );
                let texture = self.art.get(track.art_id.as_deref(), false);
                widgets::art(ui, art, texture, 6.0);
                left = art.right() + 12.0;
            }
            let title_color = if !track.available {
                ui.visuals().weak_text_color()
            } else if is_playing {
                theme::accent(dark)
            } else {
                ui.visuals().strong_text_color()
            };
            let below = if in_album {
                format!(
                    "{} · {}",
                    artist_line(track, s.unknown_artist),
                    format_time(track.duration_ms)
                )
            } else if track.album.is_empty() {
                artist_line(track, s.unknown_artist).to_string()
            } else {
                format!("{} — {}", artist_line(track, s.unknown_artist), track.album)
            };
            // At the right: "more", and before it the handle a row is carried by.
            let mut right = if chosen.is_some() {
                rect.right() - SIDE
            } else {
                rect.right() - SIDE - TOUCH
            };
            if let Some(id) = playlist.filter(|_| reorderable) {
                let grip =
                    Rect::from_min_max(pos2(right - 34.0, rect.top()), pos2(right, rect.bottom()));
                self.phone.reorder_grip(
                    ui,
                    ReorderList::Playlist(id),
                    row.key,
                    index,
                    grip,
                    s.phone_reorder,
                );
                right = grip.left();
            }
            let text = Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom()));
            two_lines(
                ui,
                text,
                RichText::new(&track.title)
                    .font(font(16.5))
                    .color(title_color),
                Some(RichText::new(below).font(font(13.5)).color(theme::dim(ui))),
            );
            row_line(ui, left);
            // (While songs are being chosen the rows offer nothing else.)
            if is_chosen.is_some() {
                return;
            }
            if more_button(ui, s.phone_more, rect) || response.long_touched() {
                let in_playlist = playlist.map(|id| (id, row.key as i64));
                self.phone.sheet = Some(self.phone_song_sheet(track, in_playlist, None));
            } else if response.clicked() {
                let tracks: Vec<TrackId> = rows
                    .iter()
                    .map(|row| snapshot.tracks[row.idx as usize].id)
                    .collect();
                actions.push(Action::PlayTracks(tracks, index));
            }
        });
        if let Some(chosen) = chosen
            && let Some(state) = self.views.get_mut(nav)
        {
            state.selection = chosen;
        }
        if let Some(id) = playlist
            && let Some((item, to)) = self.phone.follow_reorder(
                ui,
                ReorderList::Playlist(id),
                all_rows,
                ROW,
                rows.len(),
                self.touch_taken,
                |index| rows.get(index).map(|row| row.key),
            )
        {
            actions.push(Action::MovePlaylistItems(id, vec![item as i64], to));
        }
    }

    /// Albums, two to a row.
    fn phone_album_grid(&mut self, ui: &mut Ui, rows: &[Row], actions: &mut Vec<Action>) {
        let s = self.s();
        let width = ui.available_width();
        let columns = ((width / 190.0).floor() as usize).max(2);
        let gap = 14.0;
        let cell = (width - 2.0 * SIDE - gap * (columns as f32 - 1.0)) / columns as f32;
        let height = cell + 54.0;
        let snapshot = self.snapshot.clone();
        ui.add_space(8.0);
        virtual_rows(
            ui,
            "albums",
            rows.len().div_ceil(columns),
            height,
            |ui, line| {
                let rect = ui.max_rect();
                for column in 0..columns {
                    let Some(row) = rows.get(line * columns + column) else {
                        break;
                    };
                    let Some(album) = snapshot.albums().get(row.idx as usize) else {
                        continue;
                    };
                    let cell_rect = Rect::from_min_size(
                        pos2(
                            rect.left() + SIDE + column as f32 * (cell + gap),
                            rect.top(),
                        ),
                        vec2(cell, height),
                    );
                    let title = lists::album_title(album, &snapshot, s.unknown_album);
                    let response = ui.interact(
                        cell_rect,
                        ui.scope_id().with(("album", album.key)),
                        Sense::click(),
                    );
                    response
                        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
                    let art = Rect::from_min_size(cell_rect.min, egui::Vec2::splat(cell));
                    let texture = self
                        .art
                        .get_sized(album.art_id.as_deref(), super::art::ArtSize::Grid);
                    widgets::art(ui, art, texture, 10.0);
                    if held(ui, &response) {
                        ui.painter()
                            .rect_filled(art, 10.0, Color32::from_black_alpha(60));
                    }
                    let text = Rect::from_min_max(
                        pos2(cell_rect.left() + 2.0, art.bottom() + 4.0),
                        pos2(cell_rect.right() - 2.0, cell_rect.bottom()),
                    );
                    let mut text_ui = ui.new_child(
                        UiBuilder::new()
                            .id_salt(("album-text", album.key))
                            .max_rect(text)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    text_ui.spacing_mut().item_spacing.y = 0.0;
                    text_ui.add(
                        egui::Label::new(
                            RichText::new(title)
                                .font(theme::semibold(14.5))
                                .color(ui.visuals().strong_text_color()),
                        )
                        .truncate(),
                    );
                    let artist = if album.artist.is_empty() {
                        s.unknown_artist
                    } else {
                        &album.artist
                    };
                    text_ui.add(
                        egui::Label::new(
                            RichText::new(artist).font(font(13.0)).color(theme::dim(ui)),
                        )
                        .truncate(),
                    );
                    if response.long_touched() {
                        self.phone.sheet = Some(Sheet::Album(album.key));
                    } else if response.clicked() {
                        actions.push(Action::Go(Nav::Album(album.key)));
                    }
                }
            },
        );
        ui.add_space(12.0);
    }

    fn phone_artist_rows(&mut self, ui: &mut Ui, rows: &[Row], actions: &mut Vec<Action>) {
        let s = self.s();
        let snapshot = self.snapshot.clone();
        virtual_rows(ui, "artists", rows.len(), MENU_ROW + 4.0, |ui, index| {
            let Some(artist) = snapshot.artists().get(rows[index].idx as usize) else {
                return;
            };
            let name = if artist.name.is_empty() {
                s.unknown_artist
            } else {
                &artist.name
            };
            let rect = ui.max_rect();
            let response = row_response(ui, "artist");
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
            let circle = pos2(rect.left() + SIDE + 20.0, rect.center().y);
            ui.painter()
                .circle_filled(circle, 20.0, ui.visuals().faint_bg_color);
            icons::paint(
                ui.painter(),
                Rect::from_center_size(circle, egui::Vec2::splat(18.0)),
                Icon::Person,
                ui.visuals().weak_text_color(),
            );
            let text = Rect::from_min_max(
                pos2(circle.x + 32.0, rect.top()),
                pos2(rect.right() - SIDE - 20.0, rect.bottom()),
            );
            let summary = self
                .lang
                .artist_summary(artist.albums.len(), artist.track_count);
            two_lines(
                ui,
                text,
                RichText::new(name)
                    .font(font(16.5))
                    .color(ui.visuals().strong_text_color()),
                Some(
                    RichText::new(summary)
                        .font(font(13.5))
                        .color(theme::dim(ui)),
                ),
            );
            icons::paint(
                ui.painter(),
                Rect::from_center_size(
                    pos2(rect.right() - SIDE - 6.0, rect.center().y),
                    egui::Vec2::splat(14.0),
                ),
                Icon::Forward,
                ui.visuals().weak_text_color(),
            );
            row_line(ui, circle.x + 32.0);
            if response.long_touched() {
                self.phone.sheet = Some(Sheet::Artist(artist.name.clone()));
            } else if response.clicked() {
                actions.push(Action::Go(Nav::Artist(artist.name.clone())));
            }
        });
    }

    /// The search tab: a field, what to look for, and what was found.
    fn phone_search(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let s = self.s();
        // What is shown here are songs of the whole library: a list that is opened
        // from here (a search kept as a smart playlist) is another view than this,
        // also when it was the one looked at last.
        self.nav = Nav::Songs;
        self.phone.seen_nav = Nav::Songs;
        ui.add_space(4.0);
        let mut clear = false;
        let mut save = false;
        // A search for songs can be kept as a smart playlist, as on a desk.
        let savable =
            self.phone.search_kind == SearchKind::Songs && !self.phone.query.trim().is_empty();
        // The field: a rounded box with the looking glass, the text, a way to keep the
        // search and a way to empty the field.
        let save_text = egui::WidgetText::from(RichText::new(s.smart_save_short).font(font(15.0)))
            .into_galley(ui, None, f32::INFINITY, egui::TextStyle::Button);
        let save_width = (save_text.size().x + 16.0).max(FIELD_BUTTON);
        let (outer, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), FIELD_BUTTON), Sense::hover());
        let field = outer.shrink2(vec2(SIDE, 0.0));
        ui.painter()
            .rect_filled(field, 12.0, ui.visuals().faint_bg_color);
        let mut field_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("phone-search-field")
                .max_rect(field.shrink2(vec2(10.0, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        {
            let ui = &mut field_ui;
            let (icon, _) = ui.allocate_exact_size(egui::Vec2::splat(18.0), Sense::hover());
            icons::paint(
                ui.painter(),
                icon,
                Icon::Search,
                ui.visuals().weak_text_color(),
            );
            let gap = ui.spacing().item_spacing.x;
            let room = ui.available_width()
                - if self.phone.query.is_empty() {
                    0.0
                } else {
                    FIELD_BUTTON + gap
                }
                - if savable { save_width + gap } else { 0.0 };
            let edit = egui::TextEdit::singleline(&mut self.phone.query)
                .hint_text(s.search_hint)
                .font(font(17.0))
                .frame(egui::Frame::NONE)
                .align(Align2::LEFT_CENTER)
                .desired_width(room);
            let response = ui.add(edit);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, s.search_label)
            });
            if std::mem::take(&mut self.phone.focus_search) {
                response.request_focus();
            }
            // Keeping the search is said in a word ("Save"): a plus beside the cross
            // told nobody what it adds. Each of the two is as large as a finger needs.
            if savable {
                let (rect, response) =
                    ui.allocate_exact_size(vec2(save_width, FIELD_BUTTON), Sense::click());
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, s.smart_save)
                });
                field_button_ground(ui, rect, &response);
                let color = if response.is_pointer_button_down_on() {
                    ui.visuals().strong_text_color()
                } else {
                    theme::accent(ui.visuals().dark_mode)
                };
                let at = rect.center() - save_text.size() / 2.0;
                ui.painter().galley(at, save_text, color);
                if response.clicked() {
                    save = true;
                }
            }
            if !self.phone.query.is_empty() {
                let (rect, response) =
                    ui.allocate_exact_size(egui::Vec2::splat(FIELD_BUTTON), Sense::click());
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, s.clear_search)
                });
                let color = if response.is_pointer_button_down_on() {
                    ui.visuals().strong_text_color()
                } else {
                    ui.visuals().text_color()
                };
                field_button_ground(ui, rect, &response);
                // (The cross as large as it was: the button around it grew.)
                let glyph = Rect::from_center_size(rect.center(), egui::Vec2::splat(19.0));
                icons::paint(ui.painter(), glyph, Icon::Close, color);
                if response.clicked() {
                    clear = true;
                }
            }
        }
        if clear {
            self.phone.query.clear();
            self.phone.focus_search = true;
        }
        if save {
            let typed = self.phone.query.clone();
            self.offer_to_keep_search(&typed);
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(SIDE);
            widgets::segmented(
                ui,
                "phone-search-kind",
                &mut self.phone.search_kind,
                &[
                    (SearchKind::Songs, s.phone_songs),
                    (SearchKind::Albums, s.albums),
                    (SearchKind::Artists, s.artists),
                ],
            );
        });
        ui.add_space(8.0);

        let query = self.phone.query.trim().to_string();
        if query.is_empty() {
            self.phone.search_rows.clear();
            self.phone.search_built = None;
            egui::ScrollArea::vertical()
                .id_salt("phone-search-tips")
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(36.0);
                        let (rect, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(44.0), Sense::hover());
                        icons::paint(
                            ui.painter(),
                            rect,
                            Icon::Search,
                            ui.visuals().weak_text_color(),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(s.phone_search_prompt)
                                .font(font(16.0))
                                .color(ui.visuals().strong_text_color()),
                        );
                    });
                    // How a search is narrowed: what a pointer resting on the field
                    // says on a desk.
                    ui.add_space(22.0);
                    ui.horizontal(|ui| {
                        ui.add_space(SIDE + 6.0);
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width() - SIDE - 6.0);
                            ui.spacing_mut().item_spacing.y = 8.0;
                            for line in s.phone_search_tips.lines() {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(line).font(font(13.5)).color(theme::dim(ui)),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                    });
                    ui.add_space(16.0);
                });
            return;
        }
        let kind = self.phone.search_kind;
        let stamp = (
            self.lib_generation,
            self.playlists_generation,
            query.clone(),
            kind,
        );
        // Other words are other results, shown from their top: where the results of
        // the words before were scrolled to would hide the best of them.
        let asked_anew = self
            .phone
            .search_built
            .as_ref()
            .is_none_or(|(_, _, words, was)| *words != query || *was != kind);
        if self.phone.search_built.as_ref() != Some(&stamp) {
            let nav = match kind {
                SearchKind::Songs => Nav::Songs,
                SearchKind::Albums => Nav::Albums,
                SearchKind::Artists => Nav::Artists,
            };
            self.phone.search_rows = self.rows_for(&nav, &query);
            self.phone.search_built = Some(stamp);
        }
        let rows = std::mem::take(&mut self.phone.search_rows);
        if rows.is_empty() {
            widgets::empty_state(ui, Icon::Search, s.empty_search, s.empty_search_hint);
        } else {
            let mut area = egui::ScrollArea::vertical()
                .id_salt(("phone-search", kind))
                .auto_shrink(false);
            if asked_anew {
                area = area.vertical_scroll_offset(0.0);
            }
            let shown = area.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                match kind {
                    SearchKind::Songs => self.phone_track_rows(ui, &Nav::Songs, &rows, actions),
                    SearchKind::Albums => self.phone_album_grid(ui, &rows, actions),
                    SearchKind::Artists => self.phone_artist_rows(ui, &rows, actions),
                }
                ui.add_space(12.0);
            });
            // Moving the results with a finger puts the keyboard away: it covers half
            // of them.
            let offset = shown.state.clamped_offset().y;
            if (offset - self.phone.search_offset).abs() > 2.0 && ui.input(|i| i.pointer.any_down())
            {
                ui.memory_mut(|memory| {
                    if let Some(focused) = memory.focused() {
                        memory.surrender_focus(focused);
                    }
                });
            }
            self.phone.search_offset = offset;
        }
        self.phone.search_rows = rows;
    }

    /// The playlists tab.
    fn phone_playlists(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let s = self.s();
        // (Only the rows on the screen are drawn, and only what they show is taken
        // from the lists: a library with thousands of playlists is not copied every
        // frame.)
        let (lists, smart_lists) = (self.playlists.len(), self.settings.smart_playlists.len());
        if lists == 0 && smart_lists == 0 {
            widgets::empty_state(
                ui,
                Icon::Playlist,
                s.phone_no_playlists,
                s.phone_no_playlists_hint,
            );
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("phone-playlists")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                virtual_rows(ui, "playlists", lists, MENU_ROW, |ui, index| {
                    let Some((id, name, items)) = self
                        .playlists
                        .get(index)
                        .map(|p| (p.id, p.name.clone(), p.item_count))
                    else {
                        return;
                    };
                    let rect = ui.max_rect();
                    let count = self.lang.song_count(items);
                    let tapped = self.phone_menu_row(ui, Icon::Playlist, &name, Some(&count), true);
                    // A long press offers what the page's own "more" does.
                    let held = ui
                        .interact(rect, ui.scope_id().with("menu"), Sense::click())
                        .long_touched();
                    if held {
                        self.phone.sheet = Some(Sheet::Playlist(id));
                    } else if tapped {
                        actions.push(Action::Go(Nav::Playlist(id)));
                    }
                });
                if smart_lists > 0 {
                    ui.add_space(8.0);
                    small_heading(ui, s.phone_smart);
                    virtual_rows(ui, "smart", smart_lists, MENU_ROW, |ui, index| {
                        let Some(name) = self
                            .settings
                            .smart_playlists
                            .get(index)
                            .map(|p| p.name.clone())
                        else {
                            return;
                        };
                        let rect = ui.max_rect();
                        let tapped = self.phone_menu_row(ui, Icon::Search, &name, None, true);
                        let pressed = ui
                            .interact(rect, ui.scope_id().with("menu"), Sense::click())
                            .long_touched();
                        if pressed {
                            self.phone.sheet = Some(Sheet::Smart(name));
                        } else if tapped {
                            actions.push(Action::Go(Nav::Smart(name)));
                        }
                    });
                }
            });
    }

    /// The settings tab: the groups of settings.
    fn phone_settings(&mut self, ui: &mut Ui) {
        let s = self.s();
        let mut entries = vec![
            (Icon::Folder, s.phone_library, SettingsPage::Library),
            (Icon::Play, s.settings_playback, SettingsPage::Playback),
            (Icon::Equalizer, s.equalizer, SettingsPage::Equalizer),
            (Icon::Gear, s.settings_general, SettingsPage::General),
            (Icon::Keyboard, s.menu_user_guide, SettingsPage::Guide),
            (Icon::Info, s.settings_about, SettingsPage::About),
        ];
        if crate::platform::PHONE_KEYBOARD {
            // The keyboard is the sign of its keys there; the guide gets words.
            entries[4].0 = Icon::Lyrics;
            entries.insert(
                4,
                (
                    Icon::Keyboard,
                    s.settings_shortcuts,
                    SettingsPage::Shortcuts,
                ),
            );
        }
        let mut open = None;
        egui::ScrollArea::vertical()
            .id_salt("phone-settings")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                virtual_rows(ui, "settings", entries.len(), MENU_ROW, |ui, index| {
                    let (icon, label, page) = entries[index];
                    if self.phone_menu_row(ui, icon, label, None, true) {
                        open = Some(page);
                    }
                });
            });
        if let Some(page) = open {
            self.phone.push(Page::Settings(page));
        }
    }

    fn phone_settings_page(&mut self, ui: &mut Ui, page: SettingsPage) {
        let s = self.s();
        if page == SettingsPage::Library {
            self.phone_library_settings(ui);
            return;
        }
        if page == SettingsPage::Guide {
            egui::ScrollArea::vertical()
                .id_salt("phone-guide")
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(SIDE);
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width() - SIDE);
                            self.guide_body(ui, None);
                        });
                    });
                });
            return;
        }
        let before = self.settings.eq;
        egui::ScrollArea::vertical()
            .id_salt(("phone-settings-page", page as u8))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(SIDE - 4.0);
                    ui.vertical(|ui| {
                        let width = ui.available_width() - SIDE;
                        match page {
                            SettingsPage::Playback => {
                                ui.set_width(width);
                                self.settings_playback(ui);
                            }
                            SettingsPage::General => {
                                ui.set_width(width);
                                self.settings_general(ui);
                            }
                            SettingsPage::About => {
                                ui.set_width(width);
                                self.settings_about(ui);
                            }
                            SettingsPage::Shortcuts => {
                                ui.set_width(width);
                                self.phone_settings_shortcuts(ui);
                            }
                            SettingsPage::Equalizer => {
                                ui.set_width(width);
                                widgets::card(ui, |ui| {
                                    let state = if self.settings.eq.enabled {
                                        s.eq_on
                                    } else {
                                        s.eq_off
                                    };
                                    widgets::setting_row(
                                        ui,
                                        s.equalizer,
                                        Some(state),
                                        true,
                                        |ui| {
                                            widgets::toggle(
                                                ui,
                                                &mut self.settings.eq.enabled,
                                                s.equalizer,
                                            );
                                        },
                                    );
                                });
                                ui.add_space(14.0);
                                self.equalizer_body(ui);
                            }
                            SettingsPage::Library | SettingsPage::Guide => {}
                        }
                    });
                });
                ui.add_space(16.0);
            });
        self.settings.eq = self.settings.eq.sanitized();
        if self.settings.eq != before {
            self.core.player.send(Command::SetEq(self.settings.eq));
        }
    }

    /// Where the music is and how more gets in.
    fn phone_library_settings(&mut self, ui: &mut Ui) {
        let s = self.s();
        let scan = self.core.library.scan_status();
        let mut import_files = false;
        let mut import_folder = false;
        let mut rescan = false;
        let mut restore_removed = false;
        let mut show_damaged = false;
        let mut import_apple = false;
        let (mut export_data, mut import_data) = (false, false);
        let mut open_relink = false;
        let mut open_duplicates = false;
        let missing = self.missing_count();
        let missing_text = self.lang.missing_songs(missing);
        let mut link_folder = false;
        let mut open_files = false;
        let mut show_folder: Option<std::path::PathBuf> = None;
        let mut unlink: Option<(i64, String)> = None;
        // The folders that are used where they are: every music folder but the app's
        // own.
        let copies = crate::platform::COPIES_MUSIC_IN;
        let access = self.storage_access();
        let mut allow = false;
        let mut allow_all = false;
        // (Asked about once a second, as `storage_access` is: the right is given on a
        // page of the system's settings, and the user comes back.)
        let all_files_access = || {
            thread_local! {
                static ASKED: std::cell::Cell<Option<(Instant, bool)>> =
                    const { std::cell::Cell::new(None) };
            }
            ASKED.with(|asked| match asked.get() {
                Some((at, all)) if at.elapsed() < Duration::from_secs(1) => all,
                _ => {
                    let all = crate::platform::files::has_all_files_access();
                    asked.set(Some((Instant::now(), all)));
                    all
                }
            })
        };
        let own = copies
            .then(crate::app::paths::AppPaths::phone_music_dir)
            .flatten();
        let linked: Vec<_> = self
            .core
            .library
            .roots()
            .into_iter()
            .filter(|root| Some(&root.path) != own.as_ref())
            .collect();
        egui::ScrollArea::vertical()
            .id_salt("phone-library-settings")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(SIDE);
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width() - SIDE);
                        widgets::card(ui, |ui| {
                            if copies {
                                widgets::setting_row(
                                    ui,
                                    s.phone_music_place,
                                    Some(s.phone_music_place_desc),
                                    true,
                                    |_| {},
                                );
                                widgets::row_divider(ui);
                            } else if !access {
                                widgets::setting_row(
                                    ui,
                                    s.phone_storage_row,
                                    Some(s.phone_storage_missing),
                                    true,
                                    |ui| {
                                        allow = ui.button(s.phone_storage_allow).clicked();
                                    },
                                );
                                widgets::row_divider(ui);
                            } else if crate::platform::STORAGE_NEEDS_ACCESS
                                && crate::platform::files::offers_all_files_access()
                            {
                                // More than music, for who wants it (Android; not in
                                // the build for Google Play, which may not ask for it).
                                let all = all_files_access();
                                widgets::setting_row(
                                    ui,
                                    s.phone_all_files_row,
                                    Some(s.phone_all_files_desc),
                                    true,
                                    |ui| {
                                        if all {
                                            ui.label(
                                                RichText::new(s.phone_all_files_on)
                                                    .color(theme::dim(ui)),
                                            );
                                        } else {
                                            allow_all = ui.button(s.phone_all_files_open).clicked();
                                        }
                                    },
                                );
                                widgets::row_divider(ui);
                            }
                            let songs = self.lang.song_count(self.snapshot.len());
                            let status = if scan.running {
                                self.lang.scan_progress(scan.files_found)
                            } else {
                                songs
                            };
                            widgets::setting_row(
                                ui,
                                s.rescan,
                                Some(s.phone_rescan_desc),
                                true,
                                |ui| {
                                    if scan.running {
                                        widgets::working(ui, 16.0);
                                    } else if ui.button(s.rescan).clicked() {
                                        rescan = true;
                                    }
                                    ui.label(RichText::new(status).small().color(theme::dim(ui)));
                                },
                            );
                            // Songs that were removed stay out of every scan: this is
                            // the way back for them. Always there, also with nothing to
                            // bring back: a row that comes and goes is not found.
                            let removed = self.core.library.removed_count();
                            widgets::row_divider(ui);
                            widgets::setting_row(
                                ui,
                                s.restore_removed,
                                Some(s.restore_removed_desc),
                                true,
                                |ui| {
                                    let button = egui::Button::new(s.restore_removed_button);
                                    if ui
                                        .add_enabled(removed > 0 && !scan.running, button)
                                        .clicked()
                                    {
                                        restore_removed = true;
                                    }
                                    ui.label(
                                        RichText::new(self.lang.song_count(removed))
                                            .small()
                                            .color(theme::dim(ui)),
                                    );
                                },
                            );
                        });
                        ui.add_space(14.0);
                        widgets::card(ui, |ui| {
                            if copies {
                                widgets::setting_row(
                                    ui,
                                    s.phone_import_files,
                                    Some(s.phone_import_desc),
                                    true,
                                    |ui| {
                                        if ui.button(s.phone_import_files).clicked() {
                                            import_files = true;
                                        }
                                    },
                                );
                                widgets::row_divider(ui);
                                widgets::setting_row(ui, s.phone_import_folder, None, true, |ui| {
                                    if ui.button(s.phone_import_folder).clicked() {
                                        import_folder = true;
                                    }
                                });
                                widgets::row_divider(ui);
                            } else {
                                // Music is used where it is: single files can be
                                // played without their folder, as on a desk.
                                widgets::setting_row(
                                    ui,
                                    s.phone_open_files,
                                    Some(s.phone_open_files_desc),
                                    true,
                                    |ui| {
                                        if ui.button(s.phone_open_files).clicked() {
                                            open_files = true;
                                        }
                                    },
                                );
                                widgets::row_divider(ui);
                            }
                            widgets::setting_row(ui, s.playlists, None, true, |ui| {
                                if ui.button(s.import_m3u8).clicked() {
                                    self.pick_playlist_to_import();
                                }
                            });
                        });
                        // Folders that are read where they are.
                        ui.add_space(14.0);
                        widgets::section_title(
                            ui,
                            if copies {
                                s.phone_linked_folders
                            } else {
                                s.phone_music_folders
                            },
                        );
                        widgets::card(ui, |ui| {
                            for root in &linked {
                                let name = root.path.file_name().map_or_else(
                                    || root.path.display().to_string(),
                                    |name| name.to_string_lossy().into_owned(),
                                );
                                let state = if root.online {
                                    self.lang.song_count(root.track_count)
                                } else {
                                    s.folder_offline.to_string()
                                };
                                ui.push_id(("phone-linked", root.id), |ui| {
                                    widgets::setting_row(ui, &name, Some(&state), true, |ui| {
                                        let label = if copies {
                                            s.phone_unlink
                                        } else {
                                            s.remove_folder
                                        };
                                        if ui.button(label).clicked() {
                                            unlink =
                                                Some((root.id, root.path.display().to_string()));
                                        }
                                        if crate::platform::PHONE_FILE_MANAGER
                                            && ui.button(s.phone_show_folder).clicked()
                                        {
                                            show_folder = Some(root.path.clone());
                                        }
                                    });
                                });
                                widgets::row_divider(ui);
                            }
                            let (add, about) = if copies {
                                (s.phone_link_folder, Some(s.phone_link_folder_desc))
                            } else {
                                (s.phone_add_folder, None)
                            };
                            widgets::setting_row(ui, add, about, true, |ui| {
                                if ui.button(add).clicked() {
                                    link_folder = true;
                                }
                            });
                        });
                        widgets::section_note(
                            ui,
                            if copies {
                                s.phone_linked_hint
                            } else {
                                s.phone_folders_hint
                            },
                        );
                        // Reading every file to the end to see that it is whole, as on
                        // a desk. The damaged ones are shown in the search tab.
                        ui.add_space(18.0);
                        show_damaged = self.check_card(ui);
                        // What Apple Music knew: play counts, favourites, playlists.
                        ui.add_space(14.0);
                        widgets::section_title(ui, s.import_title);
                        widgets::card(ui, |ui| {
                            widgets::setting_row(
                                ui,
                                s.apple_import_row,
                                Some(s.apple_import_desc),
                                true,
                                |ui| {
                                    import_apple = ui.button(s.apple_import_button).clicked();
                                },
                            );
                        });
                        widgets::section_note(ui, s.phone_apple_import_hint);
                        // The library's own data, to keep or to take to another device.
                        ui.add_space(14.0);
                        widgets::section_title(ui, s.phone_data_title);
                        widgets::card(ui, |ui| {
                            widgets::setting_row(
                                ui,
                                s.data_export_row,
                                Some(s.data_export_desc),
                                true,
                                |ui| {
                                    export_data = ui.button(s.data_export_button).clicked();
                                },
                            );
                            widgets::row_divider(ui);
                            widgets::setting_row(
                                ui,
                                s.data_import_row,
                                Some(s.phone_data_import_desc),
                                true,
                                |ui| {
                                    import_data = ui.button(s.apple_import_button).clicked();
                                },
                            );
                        });
                        widgets::section_note(ui, s.phone_data_hint);
                        self.backups_card(ui, s.phone_backup_hint);
                        // Songs whose file is gone, and the way to link them to
                        // files: shown while there are any (the last of the page, so
                        // that nothing above it moves).
                        if missing > 0 {
                            ui.add_space(14.0);
                            widgets::section_title(ui, s.relink_section);
                            widgets::card(ui, |ui| {
                                widgets::setting_row(
                                    ui,
                                    s.relink_title,
                                    Some(&missing_text),
                                    true,
                                    |ui| {
                                        open_relink = ui.button(s.relink_open).clicked();
                                    },
                                );
                            });
                        }
                        // Songs that are in the library more than once (after
                        // the rest: nothing above it moves).
                        ui.add_space(14.0);
                        widgets::section_title(ui, s.dup_section);
                        widgets::card(ui, |ui| {
                            widgets::setting_row(ui, s.dup_title, Some(s.dup_hint), true, |ui| {
                                open_duplicates = ui.button(s.dup_open).clicked();
                            });
                        });
                    });
                });
                ui.add_space(16.0);
            });
        if open_relink {
            self.open_relink(None);
        }
        if open_duplicates {
            self.open_duplicates(None);
        }
        if show_damaged {
            self.phone_show_search("check:damaged");
        }
        if import_apple {
            self.pick_apple_library();
        }
        if export_data {
            self.pick_data_export();
        }
        if import_data {
            self.pick_data_import();
        }
        if restore_removed {
            self.core.library.restore_removed();
        }
        if import_files {
            self.import_music(crate::platform::PickKind::Files);
        }
        if import_folder {
            self.import_music(crate::platform::PickKind::Folder);
        }
        if link_folder {
            self.link_folder();
        }
        if open_files {
            self.pick_files();
        }
        if let Some(folder) = show_folder {
            self.reveal_path(&folder);
        }
        if allow {
            crate::platform::files::ask_storage_access();
        }
        if allow_all {
            crate::platform::files::ask_all_files_access();
        }
        if let Some((id, path)) = unlink {
            self.dialog = Some(super::dialogs::Dialog::RemoveFolder(id, path));
        }
        if rescan {
            super::reach_linked_folders(&self.events_tx);
            self.announce_scan = true;
            self.core.library.rescan();
        }
    }

    // ----- the bars at the bottom -------------------------------------------------------

    /// The tabs: `rect` is the bar, `inner` the part of it they share out.
    fn phone_tab_bar(&mut self, ui: &mut Ui, rect: Rect, inner: Rect) {
        let s = self.s();
        ui.painter().rect_filled(rect, 0.0, theme::chrome_fill(ui));
        ui.painter().hline(
            rect.x_range(),
            rect.top(),
            egui::Stroke::new(1.0, widgets::divider_color(ui)),
        );
        let dark = ui.visuals().dark_mode;
        let width = inner.width() / TABS.len() as f32;
        for (index, tab) in TABS.into_iter().enumerate() {
            let (icon, label) = match tab {
                Tab::Library => (Icon::Note, s.phone_library),
                Tab::Search => (Icon::Search, s.search_label),
                Tab::Playlists => (Icon::Playlist, s.playlists),
                Tab::Settings => (Icon::Gear, s.settings),
            };
            let cell = Rect::from_min_size(
                pos2(inner.left() + index as f32 * width, rect.top()),
                vec2(width, TAB_BAR),
            );
            let response = ui.interact(
                cell,
                ui.scope_id().with(("phone-tab", index)),
                Sense::click(),
            );
            let selected = self.phone.tab == tab;
            response
                .widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, label));
            let color = if selected {
                theme::accent(dark)
            } else {
                ui.visuals().weak_text_color()
            };
            icons::paint(
                ui.painter(),
                Rect::from_center_size(
                    pos2(cell.center().x, cell.top() + 19.0),
                    egui::Vec2::splat(22.0),
                ),
                icon,
                color,
            );
            ui.painter().text(
                pos2(cell.center().x, cell.top() + 42.0),
                Align2::CENTER_CENTER,
                label,
                font(11.0),
                color,
            );
            if response.clicked() {
                // (The open tab's own: back to its first page, if its pages may go.)
                if tab == self.phone.tab {
                    self.phone_go_first();
                } else {
                    self.phone.show_tab(tab);
                }
            }
        }
    }

    /// The bar of the playing song: tap it for the whole player.
    /// The song that plays, as a bar: `rect` is the bar, `inner` the part of it that
    /// what is on it keeps to.
    fn phone_mini_player(&mut self, ui: &mut Ui, rect: Rect, inner: Rect) {
        let s = self.s();
        let Some(current) = self.player.current else {
            return;
        };
        let track = self.track(current.track_id).cloned();
        ui.painter().rect_filled(rect, 0.0, theme::chrome_fill(ui));
        ui.painter().hline(
            rect.x_range(),
            rect.top(),
            egui::Stroke::new(1.0, widgets::divider_color(ui)),
        );
        // How far the song is, as a line along the top.
        let dark = ui.visuals().dark_mode;
        if current.duration_ms > 0 {
            let done =
                (self.player.position_now_ms() as f32 / current.duration_ms as f32).clamp(0.0, 1.0);
            ui.painter().rect_filled(
                Rect::from_min_size(rect.min, vec2(rect.width() * done, 2.0)),
                0.0,
                theme::accent(dark),
            );
        }
        let response = ui.interact(rect, ui.scope_id().with("phone-mini"), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, s.phone_now_playing)
        });
        let art = Rect::from_min_size(
            pos2(inner.left() + SIDE, rect.center().y - 22.0),
            egui::Vec2::splat(44.0),
        );
        let texture = self
            .art
            .get(track.as_ref().and_then(|t| t.art_id.as_deref()), false);
        widgets::art(ui, art, texture, 6.0);

        let playing = matches!(
            self.player.state,
            PlayState::Playing | PlayState::Loading | PlayState::Seeking
        );
        let next = Rect::from_center_size(
            pos2(inner.right() - SIDE - 16.0, rect.center().y),
            egui::Vec2::splat(TOUCH),
        );
        let play = next.translate(vec2(-TOUCH - 4.0, 0.0));
        let text = Rect::from_min_max(
            pos2(art.right() + 12.0, rect.top()),
            pos2(play.left() - 8.0, rect.bottom()),
        );
        let (title, artist) = match &track {
            Some(track) => (
                track.title.clone(),
                artist_line(track, s.unknown_artist).to_string(),
            ),
            None => (s.nothing_playing.to_string(), String::new()),
        };
        two_lines(
            ui,
            text,
            RichText::new(title)
                .font(theme::semibold(15.0))
                .color(ui.visuals().strong_text_color()),
            Some(RichText::new(artist).font(font(13.0)).color(theme::dim(ui))),
        );
        let mut tapped_button = false;
        for (button, icon, label, command) in [
            (
                play,
                if playing { Icon::Pause } else { Icon::Play },
                if playing { s.pause } else { s.play },
                Command::TogglePlayPause,
            ),
            (next, Icon::Next, s.next_track, Command::Next),
        ] {
            let button_response = ui.interact(
                button,
                ui.scope_id().with(("phone-mini-button", label)),
                Sense::click(),
            );
            button_response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            let color = if button_response.is_pointer_button_down_on() {
                theme::accent(dark)
            } else {
                ui.visuals().strong_text_color()
            };
            icons::paint(
                ui.painter(),
                Rect::from_center_size(button.center(), egui::Vec2::splat(24.0)),
                icon,
                color,
            );
            if button_response.clicked() {
                self.core.player.send(command);
                tapped_button = true;
            }
        }
        if response.clicked() && !tapped_button {
            self.phone.player_open = true;
            self.phone.player_view = PlayerView::Cover;
        }
    }

    // ----- the player -------------------------------------------------------------------

    /// The player on the whole screen, `offset` points below where it rests (while it
    /// comes up, goes away or is pulled down).
    fn phone_player(
        &mut self,
        ui: &mut Ui,
        full: Rect,
        safe: Rect,
        offset: f32,
        actions: &mut Vec<Action>,
    ) {
        let s = self.s();
        let Some(current) = self.player.current else {
            return;
        };
        let track = self.track(current.track_id).cloned();
        let down = vec2(0.0, offset);
        let area = full.translate(down);
        let safe = safe.translate(down);
        let mut player_ui = ui.new_child(UiBuilder::new().id_salt("phone-player").max_rect(area));
        player_ui.set_clip_rect(full);
        let ui = &mut player_ui;
        let dark = ui.visuals().dark_mode;
        // On its way: rounded at the top, over what is behind it.
        let corner = if offset > 0.5 { 20 } else { 0 };
        ui.painter().rect_filled(
            area,
            egui::CornerRadius {
                nw: corner,
                ne: corner,
                sw: 0,
                se: 0,
            },
            ui.visuals().panel_fill,
        );

        let header = Rect::from_min_max(safe.min, pos2(safe.right(), safe.top() + HEADER));
        let body = Rect::from_min_max(pos2(safe.left(), header.bottom()), safe.max);
        let PlayerLayout { art, controls } = player_layout(body, self.phone.player_view);

        // Pulled down by its bar (or by the cover), the player goes away. This lies
        // under the buttons of the bar: a sensor for dragging that lay over them would
        // keep taps from them.
        let mut grip = Rect::from_min_max(full.min.max(area.min), header.max);
        if matches!(
            self.phone.player_view,
            PlayerView::Cover | PlayerView::Meters
        ) {
            grip = grip.union(art);
        }
        let pull = ui.interact(grip, ui.scope_id().with("phone-player-pull"), Sense::drag());
        if pull.dragged() {
            self.phone.player_dragging = true;
            self.phone.player_drag = (self.phone.player_drag + pull.drag_delta().y).max(0.0);
        }
        if pull.drag_stopped() {
            self.phone.player_dragging = false;
            let flung = ui.input(|i| i.pointer.velocity().y) > 700.0;
            // (Not by a finger the system took: a pull from the top of the screen that
            // turned out to be the notifications or Control Center.)
            if !self.touch_taken && (self.phone.player_drag > 110.0 || flung) {
                self.phone.player_open = false;
            }
        }

        // The bar at the top: put the player away, and what to show.
        let strong = ui.visuals().strong_text_color();
        if bar_button(
            ui,
            "phone-player-close",
            pos2(header.left() + 6.0 + TOUCH / 2.0, header.center().y),
            Icon::Down,
            s.close,
            strong,
        ) {
            self.phone.player_open = false;
        }
        let view = self.phone.player_view;
        let choices = [
            (
                PlayerView::Queue,
                Icon::Queue,
                s.show_queue,
                "phone-player-queue",
            ),
            (
                PlayerView::Meters,
                Icon::Meter,
                s.show_meter,
                "phone-player-meters",
            ),
            (
                PlayerView::Lyrics,
                Icon::Lyrics,
                s.info_lyrics,
                "phone-player-lyrics",
            ),
        ];
        for (index, (choice, icon, label, id_salt)) in choices.into_iter().enumerate() {
            let centre = pos2(
                header.right() - 6.0 - TOUCH / 2.0 - index as f32 * (TOUCH - 2.0),
                header.center().y,
            );
            let color = if view == choice {
                theme::accent(dark)
            } else {
                strong
            };
            if bar_button(ui, id_salt, centre, icon, label, color) {
                // A second tap brings the cover back.
                self.phone.player_view = if view == choice {
                    PlayerView::Cover
                } else {
                    choice
                };
                if self.phone.player_view == PlayerView::Queue {
                    self.queue_scroll_forced = true;
                }
                self.phone.lyrics_line = None;
            }
        }
        let view = self.phone.player_view;
        let heading = match view {
            PlayerView::Cover => s.phone_now_playing,
            PlayerView::Queue => s.show_queue,
            PlayerView::Meters => s.show_meter,
            PlayerView::Lyrics => s.info_lyrics,
        };
        // To the left of the three buttons, as far as there is room.
        let heading_right = header.right() - 6.0 - 3.0 * (TOUCH - 2.0) - 6.0;
        let heading_left = header.left() + 6.0 + TOUCH + 4.0;
        let mut heading_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(Rect::from_min_max(
                    pos2(heading_left, header.top()),
                    pos2(heading_right.max(heading_left + 20.0), header.bottom()),
                ))
                .layout(Layout::left_to_right(Align::Center)),
        );
        heading_ui.add(
            egui::Label::new(
                RichText::new(heading)
                    .font(theme::semibold(17.0))
                    .color(strong),
            )
            .truncate(),
        );

        if view == PlayerView::Queue {
            let mut queue_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt("phone-queue")
                    .max_rect(body)
                    .layout(Layout::top_down(Align::Min)),
            );
            queue_ui.set_clip_rect(body.intersect(full));
            self.phone_queue(&mut queue_ui);
            return;
        }
        match view {
            PlayerView::Meters => self.phone_meters_guarded(ui, art),
            PlayerView::Lyrics => self.phone_lyrics(ui, art, track.as_ref(), full),
            PlayerView::Cover | PlayerView::Queue => {
                let texture = self
                    .art
                    .get(track.as_ref().and_then(|t| t.art_id.as_deref()), true);
                widgets::art_whole(ui, art, texture, 14.0);
            }
        }

        let (Controls::All(column) | Controls::Buttons(column)) = controls else {
            return;
        };
        let mut column_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("phone-player-controls")
                .max_rect(column)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut column_ui;
        ui.spacing_mut().item_spacing.y = 0.0;
        if matches!(controls, Controls::Buttons(_)) {
            self.phone_transport(ui);
            return;
        }

        // Title and artist, the heart and "more" beside them.
        let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::hover());
        let more = Rect::from_center_size(
            pos2(line.right() - TOUCH / 2.0 + 8.0, line.center().y),
            egui::Vec2::splat(TOUCH),
        );
        let heart = more.translate(vec2(-TOUCH, 0.0));
        let text = Rect::from_min_max(line.min, pos2(heart.left() - 6.0, line.bottom()));
        let to_album = player_title(ui, s, text, track.as_deref());
        if let Some(track) = &track {
            if to_album {
                actions.push(Action::Go(Nav::Album(track.album_key)));
            }
            let heart_response = ui.interact(
                heart,
                ui.scope_id().with("phone-player-heart"),
                Sense::click(),
            );
            let label = if track.favorite {
                s.remove_favorite
            } else {
                s.add_favorite
            };
            heart_response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            icons::paint(
                ui.painter(),
                Rect::from_center_size(heart.center(), egui::Vec2::splat(24.0)),
                if track.favorite {
                    Icon::HeartFilled
                } else {
                    Icon::Heart
                },
                if track.favorite {
                    theme::accent(dark)
                } else {
                    ui.visuals().text_color()
                },
            );
            if heart_response.clicked() {
                actions.push(Action::SetFavorite(vec![track.id], !track.favorite));
            }
            let more_response = ui.interact(
                more,
                ui.scope_id().with("phone-player-more"),
                Sense::click(),
            );
            more_response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, s.phone_more));
            icons::paint(
                ui.painter(),
                Rect::from_center_size(more.center(), egui::Vec2::splat(24.0)),
                Icon::More,
                ui.visuals().text_color(),
            );
            if more_response.clicked() {
                self.phone.sheet = Some(self.phone_song_sheet(track, None, None));
            }
        }
        ui.add_space(10.0);
        self.phone_seek_bar(ui);
        ui.add_space(8.0);
        self.phone_transport(ui);
        ui.add_space(14.0);
        self.phone_volume(ui);
    }

    /// The meters, kept from taking the whole app down with them. On one phone the app
    /// ended whenever this view was shown, for a reason that could not be seen from
    /// outside (it does not happen on an emulator). A panic in drawing them is caught
    /// here: the panic hook has written it to the log, and the view says what it was
    /// in the meters' place, so that it can be read off the screen and passed on.
    fn phone_meters_guarded(&mut self, ui: &mut Ui, rect: Rect) {
        if self.phone.meters_failed.is_none() {
            let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if std::mem::take(&mut self.phone.fail_meters) {
                    panic!("asked for by a verification script");
                }
                self.phone_meters(ui, rect);
            }));
            if let Err(payload) = drawn {
                // What the panic hook noted (with the place); else the message alone.
                let message = crate::app::last_panic().unwrap_or_else(|| {
                    payload
                        .downcast_ref::<&str>()
                        .map(|text| (*text).to_owned())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_default()
                });
                self.phone.meters_failed = Some(message);
            }
        }
        let Some(message) = self.phone.meters_failed.clone() else {
            return;
        };
        let s = self.s();
        ui.painter()
            .rect_filled(rect, 14.0, meter::deck_fill(ui.visuals().dark_mode));
        let mut told = ui.new_child(
            UiBuilder::new()
                .id_salt("phone-meters-failed")
                .max_rect(rect.shrink(16.0))
                .layout(Layout::top_down(Align::Min)),
        );
        told.label(RichText::new(s.meter_failed).color(theme::dim(ui)));
        told.add_space(8.0);
        told.add(egui::Label::new(RichText::new(&message).monospace().small()).wrap());
        told.add_space(8.0);
        if told
            .add(egui::Button::new(s.copy_short).min_size(vec2(0.0, 30.0)))
            .clicked()
        {
            self.copy_text(ui.ctx(), message);
        }
    }

    /// The VU meters, the spectrum and where the sound comes from and goes to, in the
    /// place of the cover.
    fn phone_meters(&mut self, ui: &mut Ui, rect: Rect) {
        let s = self.s();
        let dark = ui.visuals().dark_mode;
        ui.painter().rect_filled(rect, 14.0, meter::deck_fill(dark));
        let inner = rect.shrink(12.0);
        // The needles follow the music only while it is sounding; otherwise they fall
        // back to rest.
        let playing = self.player.state == PlayState::Playing;
        let now = Instant::now();
        let levels = playing.then(|| self.core.player.levels());
        let mut busy = self.meter.update(levels, now);

        // At the bottom: the file, and what it is played through.
        let lines: Vec<String> = match self.signal_path() {
            Some(path) => {
                let mut source = format!("{} · {}", path.codec, path.source_format);
                if path.in_memory {
                    source.push_str(" · ");
                    source.push_str(s.info_memory);
                }
                let mut output = format!("{} · {}", path.device, path.format);
                for stage in &path.stages {
                    output.push_str(" · ");
                    output.push_str(&stage.name);
                }
                vec![source, output]
            }
            None => Vec::new(),
        };
        // (Not in a deck so low that the dials would have no room beside them.)
        let lines = if inner.height() < 120.0 {
            Vec::new()
        } else {
            lines
        };
        let readout = lines.len() as f32 * 18.0;

        let gap = 10.0;
        let dial_width = dial_width(inner.size(), gap, readout);
        let dial_height = dial_width / meter::DIAL_ASPECT;
        let left = inner.center().x - dial_width - gap / 2.0;
        let names = [s.meter_left_name, s.meter_right_name];
        let letters = [s.meter_left, s.meter_right];
        for channel in 0..2 {
            let dial = Rect::from_min_size(
                pos2(left + channel as f32 * (dial_width + gap), inner.top()),
                vec2(dial_width, dial_height),
            );
            let response = ui.interact(
                dial,
                ui.scope_id().with(("phone-vu", channel)),
                Sense::hover(),
            );
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Meter, true, names[channel]));
            meter::dial(
                ui.painter(),
                dial,
                self.meter.needles[channel].position,
                self.meter.peak_lit(channel),
                letters[channel],
                channel == 1,
            );
        }

        let mut y = inner.bottom() - readout;
        for (index, line) in lines.iter().enumerate() {
            let line_rect = Rect::from_min_max(
                pos2(inner.left() + 2.0, y),
                pos2(inner.right() - 2.0, y + 18.0),
            );
            let mut line_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt(("phone-meter-line", index))
                    .max_rect(line_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            line_ui.add(
                egui::Label::new(RichText::new(line).font(font(12.0)).color(theme::dim(ui)))
                    .truncate(),
            );
            y += 18.0;
        }

        // Between them: the spectrum, as tall as there is room for.
        let spectrum_rect = Rect::from_min_max(
            pos2(inner.left(), inner.top() + dial_height + 10.0),
            pos2(inner.right(), inner.bottom() - readout - 8.0),
        );
        if spectrum_rect.height() >= 48.0 {
            let levels = playing.then(|| {
                let mut samples = [0f32; spectrum::MAX_SAMPLES];
                self.core.player.scope_samples(&mut samples);
                let rate = self.player.output_sample_rate.unwrap_or(0);
                self.spectrum.analyse(&samples, rate)
            });
            busy |= self.spectrum.update(levels, now);
            let response = ui.interact(
                spectrum_rect,
                ui.scope_id().with("phone-spectrum"),
                Sense::hover(),
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Meter, true, s.spectrum_name)
            });
            spectrum::draw(
                ui.painter(),
                spectrum_rect,
                &self.spectrum.bars,
                &self.spectrum.caps,
            );
        } else {
            self.spectrum.suspend();
        }
        if busy {
            // Only while something moves.
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
    }

    /// The words of the song in the place of the cover; with time stamps, the line
    /// that is being sung is brought to the middle and a tap on a line goes there.
    fn phone_lyrics(&mut self, ui: &mut Ui, rect: Rect, track: Option<&Arc<Track>>, clip: Rect) {
        let s = self.s();
        ui.painter()
            .rect_filled(rect, 14.0, ui.visuals().faint_bg_color);
        let Some(track) = track else {
            return;
        };
        let details = self.extras_of(track, true);
        let inside = rect.shrink2(vec2(16.0, 12.0));
        let mut words_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("phone-lyrics")
                .max_rect(inside)
                .layout(Layout::top_down(Align::Min)),
        );
        words_ui.set_clip_rect(inside.intersect(clip));
        let ui = &mut words_ui;
        // Still being read: nothing to say yet.
        let Some(details) = details else {
            return;
        };
        let Some(lyrics) = details.lyrics.as_ref() else {
            if self.seeking_lyrics() {
                ui.label(
                    RichText::new(s.lyrics_seeking)
                        .font(font(15.0))
                        .color(theme::dim(ui)),
                );
            } else {
                widgets::empty_state(ui, Icon::Lyrics, s.phone_no_lyrics, s.phone_no_lyrics_hint);
            }
            return;
        };
        // (Which entry of the queue plays: the same song once more is sung from its
        // beginning too.)
        let Some(song) = self.player.current.map(|current| current.item_id) else {
            return;
        };
        let position = self.player.position_now_ms();
        let current = lyrics.line_at(position);
        let seek = self
            .phone
            .lyrics_words(ui, s, song, lyrics, details.lyrics_online, current);
        if let Some(position) = seek {
            self.core.player.send(Command::SeekTo(position));
        }
        // Wake up for the next line rather than for the next quarter of a second.
        if self.player.state == PlayState::Playing
            && let Some(lines) = lyrics.timed.as_ref()
            && let Some(line) = lines.get(current.map_or(0, |now| now + 1))
        {
            let wait = u64::from(line.at_ms)
                .saturating_sub(position)
                .clamp(20, 1000);
            ui.ctx().request_repaint_after(Duration::from_millis(wait));
        }
    }

    /// The seek bar with the time gone and the time left.
    fn phone_seek_bar(&mut self, ui: &mut Ui) {
        let s = self.s();
        let current = self.player.current;
        // (What the finger holds, and when it is given up: see `SeekDrag`. A finger
        // the system took chooses no place.)
        let mut bar = self.seek_bar(ui.ctx());
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = ui.available_width();
            ui.spacing_mut().interact_size.y = 30.0;
            let response = self.seek_slider(ui, &mut bar);
            // The section that is marked for repeating: its ends, on the rail.
            if let Some(section) = self.player.section
                && bar.duration_s > 0.0
            {
                super::player_bar::section_marks(ui, response.rect, section, bar.duration_s);
            }
        });
        let shown = bar.shown_s;
        let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
        let dim = theme::dim(ui);
        ui.painter().text(
            line.left_center(),
            Align2::LEFT_CENTER,
            format_time((shown * 1000.0) as u64),
            font(12.5),
            dim,
        );
        // At the right: the whole length or what is left of it; a tap changes which.
        let remaining = self.settings.show_remaining_time;
        let total_ms = current.map(|current| current.duration_ms);
        let text = super::player_bar::length_text(total_ms, shown, remaining);
        ui.painter().text(
            line.right_center(),
            Align2::RIGHT_CENTER,
            text,
            font(12.5),
            dim,
        );
        let hit = Rect::from_min_max(
            pos2(line.right() - 64.0, line.top() - 8.0),
            pos2(line.right(), line.bottom() + 8.0),
        );
        let response = ui.interact(hit, ui.scope_id().with("phone-time"), Sense::click());
        let label = if remaining {
            s.phone_show_total
        } else {
            s.phone_show_left
        };
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        if response.clicked() {
            self.settings.show_remaining_time = !remaining;
        }
    }

    /// Shuffle, previous, play, next, repeat.
    fn phone_transport(&mut self, ui: &mut Ui) {
        let s = self.s();
        let player = self.core.player.clone();
        let (rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), TRANSPORT), Sense::hover());
        let dark = ui.visuals().dark_mode;
        let playing = matches!(
            self.player.state,
            PlayState::Playing | PlayState::Loading | PlayState::Seeking
        );
        let step = rect.width() / 5.0;
        let centre =
            |index: usize| pos2(rect.left() + step * (index as f32 + 0.5), rect.center().y);
        let (repeat_icon, repeat_label) = match self.player.repeat {
            RepeatMode::Off => (Icon::Repeat, s.repeat_off),
            RepeatMode::All => (Icon::Repeat, s.repeat_all),
            RepeatMode::One => (Icon::RepeatOne, s.repeat_one),
        };
        // The two at the ends are switches. What each stands at is said in words below
        // it, and one that is on stands on a tinted ground; one that is off is grey.
        // (By colour alone, dark for off and the accent for on, the two were hard to
        // tell apart, and a phone has no pointer to hover for the words.)
        let buttons: [(Icon, &str, f32, Option<bool>, Command); 4] = [
            (
                Icon::Shuffle,
                if self.player.shuffle {
                    s.shuffle_on
                } else {
                    s.shuffle_off
                },
                24.0,
                Some(self.player.shuffle),
                Command::SetShuffle(!self.player.shuffle),
            ),
            (
                Icon::Previous,
                s.previous_track,
                34.0,
                None,
                Command::Previous,
            ),
            (Icon::Next, s.next_track, 34.0, None, Command::Next),
            (
                repeat_icon,
                repeat_label,
                24.0,
                Some(self.player.repeat != RepeatMode::Off),
                Command::SetRepeat(next_repeat(self.player.repeat)),
            ),
        ];
        for (index, (icon, label, size, switch, command)) in buttons.into_iter().enumerate() {
            let slot = if index >= 2 { index + 1 } else { index };
            let hit = Rect::from_center_size(centre(slot), egui::Vec2::splat(TOUCH + 8.0));
            let response = ui.interact(
                hit,
                ui.scope_id().with(("phone-transport", slot)),
                Sense::click(),
            );
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            let pressed = response.is_pointer_button_down_on();
            let (at, color) = match switch {
                Some(on) => {
                    let color = match (on, pressed) {
                        (true, _) => theme::accent(dark),
                        (false, true) => ui.visuals().text_color(),
                        (false, false) => theme::dim(ui),
                    };
                    let at = hit.center() - vec2(0.0, 9.0);
                    if on {
                        ui.painter().rect_filled(
                            Rect::from_center_size(at, vec2(48.0, 32.0)),
                            10.0,
                            theme::accent(dark).gamma_multiply(0.16),
                        );
                    }
                    ui.painter().text(
                        pos2(hit.center().x, hit.center().y + 19.0),
                        Align2::CENTER_CENTER,
                        label,
                        font(11.0),
                        color,
                    );
                    (at, color)
                }
                None if pressed => (hit.center(), theme::dim(ui)),
                None => (hit.center(), ui.visuals().strong_text_color()),
            };
            icons::paint(
                ui.painter(),
                Rect::from_center_size(at, egui::Vec2::splat(size)),
                icon,
                color,
            );
            if response.clicked() {
                player.send(command);
            }
        }
        // Play or pause, in the middle.
        let hit = Rect::from_center_size(centre(2), egui::Vec2::splat(72.0));
        let label = if playing { s.pause } else { s.play };
        let response = ui.interact(hit, ui.scope_id().with("phone-play"), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        let fill = if response.is_pointer_button_down_on() {
            theme::accent(dark).gamma_multiply(0.8)
        } else {
            theme::accent(dark)
        };
        ui.painter().circle_filled(hit.center(), 34.0, fill);
        let ink = if dark {
            Color32::from_rgb(0x14, 0x14, 0x18)
        } else {
            Color32::WHITE
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(hit.center(), egui::Vec2::splat(30.0)),
            if playing { Icon::Pause } else { Icon::Play },
            ink,
        );
        if response.clicked() {
            player.send(Command::TogglePlayPause);
        }
    }

    /// The app's own volume (the buttons of the phone set the phone's).
    fn phone_volume(&mut self, ui: &mut Ui) {
        let s = self.s();
        let mut volume = self.player.volume;
        let mut mute = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let (icon, _) = ui.allocate_exact_size(egui::Vec2::splat(20.0), Sense::hover());
            // The speaker silences the app, and brings the sound back as it was.
            let speaker = ui.interact(
                icon.expand(12.0),
                ui.scope_id().with("phone-mute"),
                Sense::click(),
            );
            let label = if volume <= 0.001 { s.unmute } else { s.mute };
            speaker.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            mute = speaker.clicked();
            icons::paint(
                ui.painter(),
                icon,
                if volume <= 0.001 {
                    Icon::VolumeMuted
                } else {
                    Icon::Volume
                },
                theme::dim(ui),
            );
            ui.spacing_mut().slider_width = ui.available_width() - 4.0;
            ui.spacing_mut().interact_size.y = 28.0;
            let response = ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false));
            response.widget_info(|| {
                egui::WidgetInfo::slider(true, f64::from(volume), s.phone_app_volume)
            });
            if response.changed() {
                self.core.player.send(Command::SetVolume(volume));
                self.player.volume = volume;
            }
        });
        if mute {
            self.toggle_mute();
        }
        // What is set for this song or this evening, said in words; a tap on one
        // switches it off, as on a desk.
        let accent = theme::accent(ui.visuals().dark_mode);
        let note = |ui: &mut Ui, text: String| {
            ui.add(
                egui::Label::new(RichText::new(text).font(font(13.5)).color(accent))
                    .sense(Sense::click()),
            )
            .clicked()
        };
        let section = self.section_words();
        let paced = self.player.speed_percent != 100;
        if self.player.stop_after_current
            || self.player.sleep_at.is_some()
            || section.is_some()
            || paced
        {
            ui.add_space(6.0);
        }
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            if let Some(words) = section
                && note(ui, words)
            {
                self.core.player.send(Command::ClearSection);
            }
            if self.player.stop_after_current && note(ui, s.stop_after_short.to_string()) {
                self.core.player.send(Command::SetStopAfterCurrent(false));
            }
            // Another speed than the songs' own: a tap sets it back.
            let speed = crate::i18n::Lang::speed_label(self.player.speed_percent);
            if paced && note(ui, format!("{} {speed}", s.speed)) {
                self.settings.speed_percent = 100;
                self.core.player.send(Command::SetSpeed(100));
            }
            if let Some(at) = self.player.sleep_at {
                let left = at.saturating_duration_since(Instant::now()).as_secs();
                let text = format!("{} {}:{:02}", s.menu_sleep_timer, left / 60, left % 60);
                if note(ui, text) {
                    self.core.player.send(Command::SetSleepTimer(None));
                }
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            }
        });
    }

    /// The queue, in the player.
    fn phone_queue(&mut self, ui: &mut Ui) {
        let s = self.s();
        let queue = self.player.queue.clone();
        let current = self.player.current.map(|c| c.item_id);
        if queue.is_empty() {
            widgets::empty_state(ui, Icon::Queue, s.empty_queue, "");
            return;
        }
        let mut clear = false;
        let mut keep = false;
        // While entries are being chosen a tap chooses, and the bar offers what to do
        // with the chosen ones.
        self.queue_selection
            .retain(|id| queue.iter().any(|item| item.id == *id));
        let selecting = self.phone.queue_selecting;
        let accent = theme::accent(ui.visuals().dark_mode);
        let mut toggle_selecting = false;
        let mut act = false;
        ui.horizontal(|ui| {
            ui.add_space(SIDE);
            let count = if selecting {
                self.lang.selected_count(self.queue_selection.len())
            } else {
                self.lang.song_count(queue.len())
            };
            ui.label(RichText::new(count).font(font(13.5)).color(theme::dim(ui)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(SIDE - 6.0);
                ui.spacing_mut().item_spacing.x = 6.0;
                if selecting {
                    toggle_selecting = edit::word_button(ui, s.phone_done, accent);
                    act = edit::word_button(ui, s.phone_selected_songs, accent);
                    return;
                }
                toggle_selecting = edit::word_button(ui, s.phone_select, accent);
                ui.add_space(4.0);
                if ui
                    .add(egui::Button::new(
                        RichText::new(s.clear_queue).font(font(14.0)),
                    ))
                    .clicked()
                {
                    clear = true;
                }
                // The queue as it is, kept as a playlist.
                let save = ui.add(egui::Button::new(
                    RichText::new(s.queue_save).font(font(14.0)),
                ));
                save.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, s.queue_save_hint)
                });
                if save.clicked() {
                    keep = true;
                }
            });
        });
        ui.add_space(4.0);
        let snapshot = self.snapshot.clone();
        // (A song of a media server or a network folder is not in the library.)
        let remote = self.remote.clone();
        let scroll_to = std::mem::take(&mut self.queue_scroll_forced)
            .then(|| current.and_then(|id| queue.iter().position(|item| item.id == id)))
            .flatten();
        let mut area = egui::ScrollArea::vertical()
            .id_salt("phone-queue-list")
            .auto_shrink(false);
        if let Some(index) = scroll_to {
            area = area.vertical_scroll_offset((index as f32 * ROW - ROW).max(0.0));
        }
        area.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let all_rows = virtual_rows(ui, "queue", queue.len(), ROW, |ui, index| {
                let item = queue[index];
                let track = if crate::library::Library::is_remote(item.track) {
                    remote.get(&item.track)
                } else {
                    snapshot.get(item.track)
                };
                let Some(track) = track else {
                    return;
                };
                let rect = ui.max_rect();
                let response = row_response(ui, "queue");
                // (A tap chooses the entry or lets it go: taken first, so that what
                // is told and drawn of the row is what the tap made of it.)
                if selecting && response.clicked() && !self.queue_selection.remove(&item.id) {
                    self.queue_selection.insert(item.id);
                }
                let chosen = self.queue_selection.contains(&item.id);
                song_row_info(&response, &track.title, selecting.then_some(chosen));
                let dark = ui.visuals().dark_mode;
                let is_current = current == Some(item.id);
                if selecting {
                    if is_current {
                        ui.painter().rect_filled(
                            rect,
                            0.0,
                            theme::accent(dark).gamma_multiply(if dark { 0.16 } else { 0.10 }),
                        );
                    }
                } else if self.phone.is_carried(ReorderList::Queue, item.id) {
                    ui.painter().rect_filled(
                        rect,
                        0.0,
                        theme::accent(dark).gamma_multiply(if dark { 0.28 } else { 0.18 }),
                    );
                } else if is_current {
                    ui.painter().rect_filled(
                        rect,
                        0.0,
                        theme::accent(dark).gamma_multiply(if dark { 0.16 } else { 0.10 }),
                    );
                }
                let mut left = rect.left() + SIDE;
                if selecting {
                    choice_circle(ui, pos2(left + 12.0, rect.center().y), chosen);
                    left += 36.0;
                }
                let art = Rect::from_min_size(
                    pos2(left, rect.center().y - 23.0),
                    egui::Vec2::splat(46.0),
                );
                let texture = self.art.get(track.art_id.as_deref(), false);
                widgets::art(ui, art, texture, 6.0);
                // The handle by which the row is carried to another place in the queue.
                let grip = Rect::from_min_max(
                    pos2(rect.right() - SIDE - TOUCH - 34.0, rect.top()),
                    pos2(rect.right() - SIDE - TOUCH, rect.bottom()),
                );
                let text_right = if selecting {
                    rect.right() - SIDE
                } else {
                    self.phone.reorder_grip(
                        ui,
                        ReorderList::Queue,
                        item.id,
                        index,
                        grip,
                        s.phone_reorder,
                    );
                    grip.left()
                };
                let text = Rect::from_min_max(
                    pos2(art.right() + 12.0, rect.top()),
                    pos2(text_right, rect.bottom()),
                );
                let color = if is_current {
                    theme::accent(dark)
                } else {
                    ui.visuals().strong_text_color()
                };
                two_lines(
                    ui,
                    text,
                    RichText::new(&track.title).font(font(16.5)).color(color),
                    Some(
                        RichText::new(artist_line(track, s.unknown_artist))
                            .font(font(13.5))
                            .color(theme::dim(ui)),
                    ),
                );
                row_line(ui, art.right() + 12.0);
                if selecting {
                    return;
                }
                if more_button(ui, s.phone_more, rect) || response.long_touched() {
                    self.phone.sheet = Some(self.phone_song_sheet(track, None, Some(item.id)));
                } else if response.clicked() {
                    self.core.player.send(Command::JumpTo(item.id));
                }
            });
            if let Some((item, to_index)) = self.phone.follow_reorder(
                ui,
                ReorderList::Queue,
                all_rows,
                ROW,
                queue.len(),
                self.touch_taken,
                |index| queue.get(index).map(|item| item.id),
            ) {
                self.core.player.send(Command::MoveItems {
                    ids: vec![item],
                    to_index,
                });
            }
            ui.add_space(12.0);
        });
        if clear {
            self.core.player.send(Command::ClearQueue);
        }
        if keep {
            // (A playlist holds songs of the library: those of a server are left out,
            // and a queue of nothing else is told so, as on a desk.)
            let tracks: Vec<TrackId> = queue
                .iter()
                .map(|item| item.track)
                .filter(|id| !crate::library::Library::is_remote(*id))
                .collect();
            if tracks.is_empty() {
                self.info_toast(s.notice_not_for_network);
            } else {
                self.dialog = Some(Dialog::new_playlist(s.untitled_playlist, tracks));
            }
        }
        if toggle_selecting {
            self.phone.queue_selecting = !selecting;
            self.queue_selection.clear();
        }
        if act {
            if self.queue_selection.is_empty() {
                self.info_toast(s.phone_nothing_selected);
            } else {
                self.phone.sheet = Some(Sheet::QueueSelection);
            }
        }
    }

    // ----- sheets and messages ----------------------------------------------------------

    /// A message, above the bars at the bottom.
    fn phone_toast(&mut self, ctx: &egui::Context, safe: Rect, above: f32) {
        let showing_transient = self.toast.is_some();
        let Some(toast) = self.toast.as_ref().or(self.alert.as_ref()) else {
            return;
        };
        let s = self.s();
        let dark = ctx.global_style().visuals.dark_mode;
        let fill = match (toast.warning, dark) {
            (true, true) => Color32::from_rgb(0x4A, 0x39, 0x1A),
            (true, false) => Color32::from_rgb(0xFF, 0xF1, 0xD0),
            (false, true) => Color32::from_rgb(0x30, 0x30, 0x38),
            (false, false) => Color32::from_rgb(0xEC, 0xEC, 0xF2),
        };
        let mut dismiss = false;
        let mut run: Option<ToastAction> = None;
        // (Where the notice's button was drawn: for verification.)
        let mut button_at = None;
        let width = safe.width() - 2.0 * 12.0;
        egui::Area::new(egui::Id::unique("phone-toast"))
            .order(egui::Order::Foreground)
            .pivot(Align2::CENTER_BOTTOM)
            .fixed_pos(pos2(safe.center().x, above - 8.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(fill)
                    .corner_radius(12.0)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(width - 24.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if widgets::icon_button(ui, Icon::Close, s.dismiss, 32.0, false)
                                    .clicked()
                                {
                                    dismiss = true;
                                }
                                if let Some((label, action)) = &toast.action {
                                    let button = ui.button(label);
                                    button_at = Some(button.rect);
                                    if button.clicked() {
                                        run = Some(action.clone());
                                    }
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&toast.text).font(font(14.0)),
                                        )
                                        .wrap(),
                                    );
                                });
                            });
                        });
                    });
            });
        self.toast_button_at = button_at;
        if let Some(action) = run {
            let mut run_left_a_toast = false;
            match action {
                ToastAction::RetryOutput => self.core.player.send(Command::RetryOutput),
                ToastAction::OpenPlaybackSettings => {
                    self.phone.player_open = false;
                    // (As a tap on the tab does: what the tab that is left was in the
                    // middle of, choosing songs or moving one, ends.)
                    self.phone_end_selection();
                    self.phone.show_first(Tab::Settings);
                    self.phone
                        .stack()
                        .push(Page::Settings(SettingsPage::Playback));
                }
                ToastAction::RestorePlaylist(id, tracks) => self.restore_playlist(id, tracks),
                ToastAction::KeepLinks => {
                    // (What comes of it takes the strip's place.)
                    self.toast = None;
                    self.keep_links_again();
                    run_left_a_toast = true;
                }
                ToastAction::UndoRelink(linked) => {
                    // (What comes of it takes the strip's place.)
                    self.toast = None;
                    self.undo_relink(linked);
                    run_left_a_toast = true;
                }
                ToastAction::UndoCorrection(done) => {
                    // (What comes of it takes the strip's place.)
                    self.toast = None;
                    self.undo_correction(done);
                    run_left_a_toast = true;
                }
                ToastAction::ImportAgain { folder } => {
                    let kind = if folder {
                        crate::platform::PickKind::Folder
                    } else {
                        crate::platform::PickKind::Files
                    };
                    self.import_music(kind);
                }
            }
            dismiss = !run_left_a_toast;
        }
        if dismiss {
            if showing_transient {
                self.toast = None;
            } else {
                self.alert = None;
            }
        }
    }

    /// The sheet that is up, if one is. It comes up from below, and goes back down at
    /// a tap outside it, when it is pulled down by its handle, or once a line of it was
    /// chosen.
    fn phone_sheet(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(sheet) = self.phone.sheet.clone() else {
            self.phone.sheet_since = None;
            self.phone.sheet_leaving = None;
            self.phone.sheet_drag = 0.0;
            self.phone.sheet_drawn = None;
            return;
        };
        // Another sheet than the one before: shown from its top (the sheets share one
        // scroll area, whose place would be the last one's), and the keyboard goes
        // down (a sheet brought up by holding a result while typing would be under it).
        let fresh = self.phone.sheet_drawn.as_ref() != Some(&sheet);
        if fresh {
            self.phone.sheet_drawn = Some(sheet.clone());
            if ctx.text_edit_focused()
                && let Some(focused) = ctx.memory(|memory| memory.focused())
            {
                ctx.memory_mut(|memory| memory.surrender_focus(focused));
            }
        }
        let full = ctx.viewport_rect();
        let safe = ctx.content_rect();
        let dark = ctx.global_style().visuals.dark_mode;
        if self
            .phone
            .sheet_leaving
            .as_ref()
            .is_some_and(|(_, leaving)| *leaving != sheet)
        {
            // Another sheet was asked for while one was going: that one comes up.
            self.phone.sheet_leaving = None;
            self.phone.sheet_since = Some(Instant::now());
            self.phone.sheet_drag = 0.0;
        }
        let since = *self.phone.sheet_since.get_or_insert_with(Instant::now);
        let mut up = ease_out(since.elapsed().as_secs_f32() / RISE);
        if up < 1.0 {
            ctx.request_repaint();
        }
        // On its way down: nothing on it answers any more, and then it is gone.
        let leaving = match &self.phone.sheet_leaving {
            Some((started, _)) => {
                let gone = started.elapsed().as_secs_f32() / SHEET_FALL;
                if gone >= 1.0 {
                    self.phone.sheet = None;
                    self.phone.sheet_since = None;
                    self.phone.sheet_leaving = None;
                    self.phone.sheet_drag = 0.0;
                    return;
                }
                up *= 1.0 - gone * gone;
                ctx.request_repaint();
                true
            }
            None => false,
        };
        // What is behind is dimmed; a tap there puts the sheet away. (Neither area is
        // kept inside the safe area: the dimming covers the whole screen and the sheet
        // starts below its lower edge.)
        let dim = (if dark { 150.0 } else { 90.0 }) * up;
        let close_label = self.s().close;
        let backdrop = egui::Area::new(egui::Id::unique("phone-sheet-backdrop"))
            .order(egui::Order::Middle)
            .constrain(false)
            .fade_in(false)
            .fixed_pos(full.min)
            .show(ctx, |ui| {
                ui.set_clip_rect(full);
                let response = ui.allocate_rect(full, Sense::click());
                // (What a screen reader says of it: what a tap there does.)
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, close_label)
                });
                ui.painter()
                    .rect_filled(full, 0.0, Color32::from_black_alpha(dim as u8));
                response.clicked()
            })
            .inner;
        let fill = if dark {
            Color32::from_rgb(0x26, 0x26, 0x2C)
        } else {
            Color32::WHITE
        };
        let mut close = backdrop;
        let below_safe = full.bottom() - safe.bottom();
        // Below the screen's edge by what has not come up yet and what it was pulled.
        let height = if self.phone.sheet_height > 0.0 {
            self.phone.sheet_height
        } else {
            420.0
        };
        let lowered = (1.0 - up) * height + self.phone.sheet_drag;
        // As wide as the screen when that is narrow; on a wide one (a phone on its
        // side) a sheet of that width would be mostly empty.
        let width = safe.width().min(SHEET_WIDTH);
        let shown = egui::Area::new(egui::Id::unique("phone-sheet"))
            .order(egui::Order::Foreground)
            .constrain(false)
            .fade_in(false)
            .pivot(Align2::CENTER_BOTTOM)
            .fixed_pos(pos2(safe.center().x, full.bottom() + lowered))
            .show(ctx, |ui| {
                ui.set_clip_rect(full);
                if leaving {
                    ui.visuals_mut().disabled_alpha = 1.0;
                    ui.disable();
                }
                egui::Frame::new()
                    .fill(fill)
                    .corner_radius(egui::CornerRadius {
                        nw: 18,
                        ne: 18,
                        sw: 0,
                        se: 0,
                    })
                    .show(ui, |ui| {
                        ui.set_width(width);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        // The handle at the top: pull it down and the sheet goes.
                        let (handle, pull) =
                            ui.allocate_exact_size(vec2(width, 26.0), Sense::drag());
                        ui.painter().rect_filled(
                            Rect::from_center_size(handle.center(), vec2(38.0, 5.0)),
                            3.0,
                            widgets::divider_color(ui),
                        );
                        if pull.dragged() {
                            self.phone.sheet_dragging = true;
                            self.phone.sheet_drag =
                                (self.phone.sheet_drag + pull.drag_delta().y).max(0.0);
                        }
                        if pull.drag_stopped() {
                            self.phone.sheet_dragging = false;
                            let flung = ui.input(|i| i.pointer.velocity().y) > 600.0;
                            if !self.touch_taken && (self.phone.sheet_drag > 70.0 || flung) {
                                close = true;
                            }
                        }
                        let limit = (safe.height() * 0.72).max(200.0);
                        let mut items = egui::ScrollArea::vertical()
                            .id_salt("phone-sheet-items")
                            .max_height(limit);
                        if fresh {
                            items = items.vertical_scroll_offset(0.0);
                        }
                        items.show(ui, |ui| {
                            ui.set_width(width);
                            if self.phone_sheet_items(ui, &sheet, actions) {
                                close = true;
                            }
                        });
                        ui.add_space(8.0 + below_safe);
                    });
            });
        self.phone.sheet_height = shown.response.rect.height();
        // Let go of without going away: it comes back up.
        if !self.phone.sheet_dragging && !leaving && !close && self.phone.sheet_drag > 0.0 {
            self.phone.sheet_drag = settle(ctx, self.phone.sheet_drag);
        }
        // Another sheet may have been put up from this one: only this one goes.
        if close && !leaving && self.phone.sheet.as_ref() == Some(&sheet) {
            self.phone.sheet_leaving = Some((Instant::now(), sheet));
            self.phone.sheet_dragging = false;
            ctx.request_repaint();
        }
    }

    /// A line of a sheet: an icon and what it does. True when it was tapped.
    fn sheet_item(ui: &mut Ui, icon: Icon, label: &str, warning: bool) -> bool {
        let look = if warning { Look::Warning } else { Look::Plain };
        sheet_line(ui, icon, label, look, true)
    }

    /// The heading of a sheet: what it is about.
    fn sheet_heading(ui: &mut Ui, title: &str, below: &str) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::hover());
        let text = Rect::from_min_max(
            pos2(rect.left() + SIDE + 4.0, rect.top()),
            pos2(rect.right() - SIDE, rect.bottom()),
        );
        two_lines(
            ui,
            text,
            RichText::new(title)
                .font(theme::semibold(16.0))
                .color(ui.visuals().strong_text_color()),
            (!below.is_empty())
                .then(|| RichText::new(below).font(font(13.5)).color(theme::dim(ui))),
        );
        ui.painter().hline(
            rect.x_range(),
            rect.bottom(),
            egui::Stroke::new(1.0, widgets::divider_color(ui)),
        );
    }

    /// The lines of `sheet`. True when the sheet is done with.
    fn phone_sheet_items(&mut self, ui: &mut Ui, sheet: &Sheet, actions: &mut Vec<Action>) -> bool {
        let s = self.s();
        match sheet {
            Sheet::Track {
                track,
                playlist,
                queue_item,
                lines,
            } => {
                let Some(track) = self.track(*track).cloned() else {
                    return true;
                };
                Self::sheet_heading(ui, &track.title, artist_line(&track, s.unknown_artist));
                let artist = self.phone_artist_page(&track);
                let now = SongNow {
                    rating: self.rating_words(track.rating),
                    favorite: track.favorite,
                    playing: self.player.current.map(|c| c.track_id) == Some(track.id),
                    missing: self.is_missing_song(track.id),
                    artist: artist.is_some(),
                    stop_after: self.player.stop_after_current,
                    section: self.section_step(),
                    repeating: self
                        .player
                        .section
                        .is_some_and(|section| section.to_ms.is_some()),
                };
                let Some(tapped) = song_sheet_lines(ui, s, lines, &now) else {
                    return false;
                };
                let ids = vec![track.id];
                match tapped {
                    SongLine::Relink => actions.push(Action::RelinkMissing(track.id)),
                    SongLine::PlayNext => actions.push(Action::PlayNext(ids)),
                    SongLine::Enqueue => {
                        actions.push(Action::Enqueue(ids));
                        self.info_toast(self.lang.added_to_queue(1));
                    }
                    SongLine::PlaySimilar => actions.push(Action::PlaySimilar(track.id)),
                    SongLine::AddToPlaylist => {
                        self.phone.sheet = Some(Sheet::AddToPlaylist(ids));
                        return false;
                    }
                    SongLine::Rating => {
                        self.phone.sheet = Some(Sheet::Rating(ids));
                        return false;
                    }
                    SongLine::Favorite => actions.push(Action::SetFavorite(ids, !track.favorite)),
                    SongLine::GoToAlbum => actions.push(Action::Go(Nav::Album(track.album_key))),
                    SongLine::GoToArtist => {
                        if let Some(artist) = artist {
                            actions.push(Action::Go(Nav::Artist(artist)));
                        }
                    }
                    SongLine::Info => {
                        self.phone.sheet = Some(Sheet::Info(track.id));
                        return false;
                    }
                    SongLine::ShowInFolder => actions.push(Action::Reveal(track.id)),
                    SongLine::ShowInSongs => {
                        if let Some(state) = self.views.get_mut(&Nav::Songs) {
                            state.query.clear();
                        }
                        self.phone.reveal = Some((Nav::Songs, track.id));
                        actions.push(Action::Go(Nav::Songs));
                    }
                    SongLine::StopAfter => {
                        self.core
                            .player
                            .send(Command::SetStopAfterCurrent(!now.stop_after));
                    }
                    SongLine::Section => self.core.player.send(Command::MarkSection),
                    SongLine::Sleep => {
                        self.phone.sheet = Some(Sheet::Sleep);
                        return false;
                    }
                    SongLine::RemoveFromQueue => {
                        if let Some(item) = queue_item {
                            self.core.player.send(Command::RemoveItems(vec![*item]));
                        }
                    }
                    SongLine::RemoveFromPlaylist => {
                        if let Some((playlist, item)) = playlist {
                            actions.push(Action::RemoveFromPlaylist(*playlist, vec![*item]));
                        }
                    }
                    SongLine::RemoveFromLibrary => {
                        actions.push(Action::RemoveFromLibrary(vec![track.id]));
                    }
                }
                true
            }
            Sheet::AddToPlaylist(tracks) => {
                Self::sheet_heading(ui, s.add_to_playlist, &self.lang.song_count(tracks.len()));
                if Self::sheet_item(ui, Icon::Plus, s.new_playlist, false) {
                    actions.push(Action::NewPlaylistWith(tracks.clone()));
                    return true;
                }
                for playlist in self.playlists.clone() {
                    if Self::sheet_item(ui, Icon::Playlist, &playlist.name, false) {
                        actions.push(Action::AddToPlaylist(playlist.id, tracks.clone()));
                        return true;
                    }
                }
                false
            }
            Sheet::Album(key) => {
                let Some(album) = self
                    .snapshot
                    .album_index(*key)
                    .and_then(|i| self.snapshot.albums().get(i as usize))
                    .cloned()
                else {
                    return true;
                };
                let title = lists::album_title(&album, &self.snapshot, s.unknown_album).to_string();
                Self::sheet_heading(ui, &title, &album.artist);
                let tracks: Vec<TrackId> = album
                    .tracks
                    .iter()
                    .filter_map(|&i| self.snapshot.tracks.get(i as usize).map(|t| t.id))
                    .collect();
                if Self::sheet_item(ui, Icon::Play, s.play_album, false) {
                    actions.push(Action::PlayTracks(tracks, 0));
                    return true;
                }
                if Self::sheet_item(ui, Icon::Play, s.play_next, false) {
                    actions.push(Action::PlayNext(tracks));
                    return true;
                }
                if Self::sheet_item(ui, Icon::Queue, s.add_to_queue, false) {
                    self.info_toast(self.lang.added_to_queue(tracks.len()));
                    actions.push(Action::Enqueue(tracks));
                    return true;
                }
                if Self::sheet_item(ui, Icon::Playlist, s.add_to_playlist, false) {
                    self.phone.sheet = Some(Sheet::AddToPlaylist(tracks));
                    return false;
                }
                if let Some(page) = album_artist_page(&self.snapshot, &album)
                    && Self::sheet_item(ui, Icon::Person, s.go_to_artist, false)
                {
                    actions.push(Action::Go(Nav::Artist(page)));
                    return true;
                }
                self.sheet_pin_item(ui, Pin::Album(*key), actions)
            }
            Sheet::Artist(name) => {
                let Some(artist) = self.snapshot.artist_named(name) else {
                    return true;
                };
                let summary = self.lang.artist_page_summary(artist);
                // (The artist's own name, whatever spelling the sheet was asked for
                // under: the pin is the artist's, one however its page was reached.)
                let shown = if artist.name.is_empty() {
                    s.unknown_artist
                } else {
                    artist.name.as_str()
                };
                let pin = Pin::Artist(artist.name.clone());
                Self::sheet_heading(ui, shown, &summary);
                if let Some(close) =
                    self.sheet_play_items(ui, actions, |app| app.phone_artist_tracks(name))
                {
                    return close;
                }
                self.sheet_pin_item(ui, pin, actions)
            }
            Sheet::Name(kind, name) => {
                let of = match kind {
                    NameKind::Genre => s.genres,
                    NameKind::Composer => s.composers,
                };
                Self::sheet_heading(ui, name, of);
                if let Some(close) = self.sheet_play_items(ui, actions, |app| {
                    let rows = app.rows_for(&kind.nav_of(name.clone()), "");
                    rows.iter()
                        .filter_map(|row| app.snapshot.tracks.get(row.idx as usize))
                        .map(|track| track.id)
                        .collect()
                }) {
                    return close;
                }
                self.sheet_pin_item(ui, kind.pin_of(name.clone()), actions)
            }
            Sheet::Sort(nav) => self.phone_sort_items(ui, nav),
            Sheet::Selection(nav) => self.phone_selection_items(ui, nav, actions),
            Sheet::QueueSelection => self.phone_queue_selection_items(ui),
            Sheet::Playlist(id) => {
                let Some(playlist) = self.playlists.iter().find(|p| p.id == *id).cloned() else {
                    return true;
                };
                Self::sheet_heading(
                    ui,
                    &playlist.name,
                    &self.lang.song_count(playlist.item_count),
                );
                let id = playlist.id;
                if let Some(close) = self.sheet_play_items(ui, actions, |app| {
                    app.core
                        .library
                        .playlist_items(id)
                        .into_iter()
                        .map(|item| item.track_id)
                        .collect()
                }) {
                    return close;
                }
                if self.sheet_pin_item(ui, Pin::Playlist(id), actions) {
                    return true;
                }
                if Self::sheet_item(ui, Icon::Keyboard, s.rename, false) {
                    self.dialog = Some(Dialog::RenamePlaylist {
                        id: playlist.id,
                        name: playlist.name.clone(),
                        focus: true,
                    });
                    return true;
                }
                if Self::sheet_item(ui, Icon::Folder, s.export_m3u8, false) {
                    self.export_playlist(playlist.id, &playlist.name);
                    return true;
                }
                if Self::sheet_item(ui, Icon::Trash, s.delete, true) {
                    self.dialog = Some(Dialog::DeletePlaylist(playlist.id, playlist.name.clone()));
                    return true;
                }
                false
            }
            Sheet::Smart(name) => {
                let query = self
                    .settings
                    .smart_playlists
                    .iter()
                    .find(|p| &p.name == name)
                    .map(|p| p.query.clone())
                    .unwrap_or_default();
                Self::sheet_heading(ui, name, &query);
                if let Some(close) = self.sheet_play_items(ui, actions, |app| {
                    app.snapshot
                        .search(&query)
                        .into_iter()
                        .filter_map(|index| app.snapshot.tracks.get(index as usize))
                        .map(|track| track.id)
                        .collect()
                }) {
                    return close;
                }
                if self.sheet_pin_item(ui, Pin::Smart(name.clone()), actions) {
                    return true;
                }
                if Self::sheet_item(ui, Icon::Search, s.smart_edit, false) {
                    actions.push(Action::EditSmart(name.clone()));
                    return true;
                }
                if Self::sheet_item(ui, Icon::Keyboard, s.rename, false) {
                    actions.push(Action::RenameSmart(name.clone()));
                    return true;
                }
                if Self::sheet_item(ui, Icon::Trash, s.delete, true) {
                    actions.push(Action::DeleteSmart(name.clone()));
                    return true;
                }
                false
            }
            Sheet::Sleep => {
                Self::sheet_heading(ui, s.menu_sleep_timer, "");
                let running = self.player.sleep_at.is_some();
                let Some(timer) = sleep_sheet_lines(ui, s, running) else {
                    return false;
                };
                let after = timer.map(|minutes| Duration::from_secs(minutes * 60));
                self.core.player.send(Command::SetSleepTimer(after));
                true
            }
            Sheet::Rating(tracks) => {
                Self::sheet_heading(ui, s.col_rating, "");
                // (Of several songs, the first says what they have.)
                let current = tracks
                    .first()
                    .and_then(|id| self.snapshot.get(*id))
                    .map_or(0, |track| track.rating);
                match rating_sheet_lines(ui, s, current) {
                    Some(stars) => {
                        actions.push(Action::SetRating(tracks.clone(), stars));
                        true
                    }
                    None => false,
                }
            }
            Sheet::Info(track) => {
                let Some(track) = self.track(*track).cloned() else {
                    return true;
                };
                Self::sheet_heading(ui, &track.title, artist_line(&track, s.unknown_artist));
                self.phone_info(ui, &track, actions)
            }
        }
    }

    /// The lines of a sheet that play or queue a group of songs: play, play next, add
    /// to the queue, add to a playlist. Which songs is worked out only when one of the
    /// lines is tapped. `None` while none is; else whether the sheet is done with.
    fn sheet_play_items(
        &mut self,
        ui: &mut Ui,
        actions: &mut Vec<Action>,
        tracks: impl FnOnce(&mut Self) -> Vec<TrackId>,
    ) -> Option<bool> {
        let s = self.s();
        let play = Self::sheet_item(ui, Icon::Play, s.play_now, false);
        let next = Self::sheet_item(ui, Icon::Play, s.play_next, false);
        let enqueue = Self::sheet_item(ui, Icon::Queue, s.add_to_queue, false);
        let add = Self::sheet_item(ui, Icon::Playlist, s.add_to_playlist, false);
        if !(play || next || enqueue || add) {
            return None;
        }
        let tracks = tracks(self);
        if tracks.is_empty() {
            return Some(true);
        }
        if play {
            actions.push(Action::PlayTracks(tracks, 0));
        } else if next {
            actions.push(Action::PlayNext(tracks));
        } else if enqueue {
            self.info_toast(self.lang.added_to_queue(tracks.len()));
            actions.push(Action::Enqueue(tracks));
        } else {
            self.phone.sheet = Some(Sheet::AddToPlaylist(tracks));
            return Some(false);
        }
        Some(true)
    }

    /// "Pin to Library" in a sheet, or "Unpin" for what is pinned. True when it was
    /// tapped.
    fn sheet_pin_item(&mut self, ui: &mut Ui, pin: Pin, actions: &mut Vec<Action>) -> bool {
        let s = self.s();
        let live = self.live_pins();
        let pinned = live.contains(&super::shown_pin(&self.snapshot, &pin));
        let label = if pinned { s.unpin } else { s.phone_pin };
        if !Self::sheet_item(ui, Icon::Pin, label, false) {
            return false;
        }
        if !pinned && live.len() >= MAX_PINS {
            self.warn_toast(s.phone_pins_full);
        } else {
            actions.push(Action::TogglePin(pin));
        }
        true
    }

    /// The artist's page a song leads to, by the name the artist pages have: the
    /// artist as those pages group the song (as the desktop's menu finds it), its album
    /// artist, in whatever spelling, or else its own artist (a compilation's "Various
    /// Artists" has no page).
    fn phone_artist_page(&self, track: &Track) -> Option<String> {
        let grouped_under = if track.album_artist.is_empty() {
            &track.artist
        } else {
            &track.album_artist
        };
        self.snapshot
            .artist_named(grouped_under)
            .or_else(|| self.snapshot.artist_named(&track.artist))
            .map(|a| a.name.clone())
    }

    /// The sheet of a song, reached in a playlist (playlist, item) or in the queue
    /// (item) if it was: its lines are decided here, as things are when it comes up.
    fn phone_song_sheet(
        &self,
        track: &Track,
        playlist: Option<(i64, i64)>,
        queue_item: Option<u64>,
    ) -> Sheet {
        let facts = SongFacts {
            missing: self.is_missing_song(track.id),
            remote: crate::library::Library::is_remote(track.id),
            artist: self.phone_artist_page(track).is_some(),
            playing: self.player.current.map(|c| c.track_id) == Some(track.id),
            in_queue: queue_item.is_some(),
            in_playlist: playlist.is_some(),
            file_manager: crate::platform::PHONE_FILE_MANAGER,
        };
        Sheet::Track {
            track: track.id,
            playlist,
            queue_item,
            lines: song_lines(facts),
        }
    }

    /// The songs of an artist, album by album.
    fn phone_artist_tracks(&self, name: &str) -> Vec<TrackId> {
        artist_songs(&self.snapshot, name)
    }
}

/// The songs of the artist `name` is a spelling of, album by album. (The artist is
/// found as its page is: a page can be open under another spelling than the one the
/// library shows the artist by, and what its sheet plays is that page's songs.)
fn artist_songs(snapshot: &crate::library::LibrarySnapshot, name: &str) -> Vec<TrackId> {
    snapshot
        .artist_named(name)
        .map(|artist| {
            snapshot
                .artist_tracks(artist)
                .into_iter()
                .filter_map(|index| snapshot.tracks.get(index as usize))
                .map(|track| track.id)
                .collect()
        })
        .unwrap_or_default()
}

/// The page of the artist an album is by, as the album's sheet leads to it: under
/// the name the library shows the artist by, which need not be the album's spelling
/// of it. None for "Various Artists" and the like, which have no page.
fn album_artist_page(
    snapshot: &crate::library::LibrarySnapshot,
    album: &crate::library::Album,
) -> Option<String> {
    snapshot
        .artist_named(&album.artist)
        .map(|artist| artist.name.clone())
}

/// The name an artist's page and sheet are headed with: the one the library shows the
/// artist by, of which `name` (what the page was reached under) is a spelling. The
/// name itself for an artist the library does not have.
fn artist_shown<'a>(snapshot: &'a crate::library::LibrarySnapshot, name: &'a str) -> &'a str {
    snapshot
        .artist_named(name)
        .map_or(name, |artist| artist.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of the windows is open, and nothing else.
    fn with_window(window: Window) -> Shown {
        Shown {
            windows: WINDOWS.map(|each| each == window),
            // (The three forms are told to the rest of the app as "a form is open".)
            form: window != Window::Dialog,
            first_tab: true,
            ..Shown::default()
        }
    }

    /// The system's Back closes a window that is open, whichever it is, and leaves
    /// what is behind it alone: the page stays, the player stays up, the app is not
    /// left. (With the window in which a missing song is linked open, Back went back
    /// a page behind it, and from the first page left the app.)
    #[test]
    fn back_closes_a_window_before_what_is_behind_it() {
        for window in WINDOWS {
            let alone = with_window(window);
            assert_eq!(alone.back(), Back::Window(window), "{window:?} alone");
            let over_everything = Shown {
                sheet: true,
                focused: true,
                player: true,
                queue_selecting: true,
                selecting: true,
                searching: true,
                page: true,
                first_tab: false,
                ..alone
            };
            assert_eq!(
                over_everything.back(),
                Back::Window(window),
                "{window:?} over a sheet, the player and a page"
            );
        }
    }

    /// An album became another one (a scan in the background found new tags): its pages
    /// are the ones of that album, where they are, on every tab. Nothing opens, closes
    /// or slides by it. (The page of the other album was opened: with it the player
    /// went down, a sheet closed, and the tab changed, by themselves.)
    #[test]
    fn an_album_that_is_another_now_moves_nothing_on_the_screen() {
        let album = |key| Page::List(Nav::Album(key));
        let artist = || Page::List(Nav::Artist("Band".into()));
        let mut phone = Phone::new();
        phone.push(artist());
        phone.push(album(1));
        phone.transition = None;
        phone.seen_nav = Nav::Album(1);
        phone.selecting = Some(Nav::Album(1));
        phone.searching = Some(Nav::Album(1));
        phone.sheet = Some(Sheet::Selection(Nav::Album(1)));
        phone.player_open = true;
        phone.follow_album((1, 2));
        assert!(phone.player_open && phone.transition.is_none() && phone.sheet_leaving.is_none());
        assert_eq!(phone.stacks[0], [artist(), album(2)]);
        assert_eq!(phone.seen_nav, Nav::Album(2));
        assert_eq!(phone.selecting, Some(Nav::Album(2)));
        assert_eq!(phone.searching, Some(Nav::Album(2)));
        assert_eq!(phone.sheet, Some(Sheet::Selection(Nav::Album(2))));
        // (With the player up the page is not what is seen.)
        assert!(!phone.shows(&Nav::Album(2)));
        phone.player_open = false;
        assert!(phone.shows(&Nav::Album(2)));
        // On another tab, under its first page.
        phone.show_tab(Tab::Settings);
        phone.sheet = Some(Sheet::Album(2));
        phone.follow_album((2, 3));
        assert!(phone.tab == Tab::Settings && phone.page().is_none());
        assert_eq!(phone.stacks[0], [artist(), album(3)]);
        assert_eq!(phone.sheet, Some(Sheet::Album(3)));
        assert!(!phone.shows(&Nav::Album(3)));
        // Two albums that are one now: one page of it, and nothing slides over itself.
        phone.show_tab(Tab::Library);
        phone.push(album(4));
        phone.follow_album((4, 3));
        assert_eq!(phone.stacks[0], [artist(), album(3)]);
        assert!(phone.transition.is_none());
    }

    /// Of two windows the one drawn last lies on top, and goes first.
    #[test]
    fn back_closes_the_window_drawn_last_first() {
        for (below, &under) in WINDOWS.iter().enumerate() {
            for &over in &WINDOWS[below + 1..] {
                let both = Shown {
                    windows: WINDOWS.map(|each| each == under || each == over),
                    form: true,
                    ..Shown::default()
                };
                assert_eq!(both.back(), Back::Window(over), "{over:?} over {under:?}");
            }
        }
    }

    /// A menu of choices (the drop-down of a setting) lies over whatever it was
    /// opened in: Back closes it, and neither the page of the settings behind it nor
    /// a window it belongs to.
    #[test]
    fn back_closes_a_menu_of_choices_before_anything_else() {
        let on_a_page = Shown {
            popup: true,
            page: true,
            ..Shown::default()
        };
        assert_eq!(on_a_page.back(), Back::Popup);
        for window in WINDOWS {
            let in_a_window = Shown {
                popup: true,
                ..with_window(window)
            };
            assert_eq!(in_a_window.back(), Back::Popup, "in {window:?}");
        }
    }

    /// A form the rest of the app knows of and the list of windows does not (one that
    /// is added later, and forgotten here): Back does nothing behind it.
    #[test]
    fn back_passes_over_no_form_it_does_not_know() {
        let unknown = Shown {
            form: true,
            page: true,
            player: true,
            ..Shown::default()
        };
        assert_eq!(unknown.back(), Back::Nothing);
        assert!(unknown.covered());
    }

    /// Everything that can be open at once, taken away from the top: each Back acts on
    /// what is topmost then, down to the first page of the first tab, where the app
    /// itself steps back.
    #[test]
    fn back_goes_down_through_what_is_open() {
        let mut shown = Shown {
            popup: true,
            windows: [true; WINDOWS.len()],
            form: true,
            sheet: true,
            focused: true,
            player: true,
            queue_selecting: true,
            selecting: true,
            searching: true,
            page: true,
            first_tab: false,
        };
        let mut steps = Vec::new();
        loop {
            let step = shown.back();
            steps.push(step);
            match step {
                Back::Popup => shown.popup = false,
                Back::Window(window) => {
                    let at = WINDOWS.iter().position(|each| *each == window).unwrap();
                    shown.windows[at] = false;
                    // (What `form_open` says once the last form is closed.)
                    shown.form = WINDOWS
                        .iter()
                        .zip(shown.windows)
                        .any(|(each, open)| open && *each != Window::Dialog);
                }
                Back::Nothing => panic!("a form nobody closes: {shown:?}"),
                Back::Sheet => shown.sheet = false,
                Back::Keyboard => shown.focused = false,
                Back::QueueSelection => shown.queue_selecting = false,
                Back::Player => shown.player = false,
                Back::Selection => shown.selecting = false,
                Back::ListSearch => shown.searching = false,
                Back::Page => shown.page = false,
                Back::FirstTab => shown.first_tab = true,
                Back::Leave => break,
            }
            assert!(steps.len() < 32, "Back goes round in circles: {steps:?}");
        }
        assert_eq!(
            steps,
            [
                Back::Popup,
                Back::Window(Window::Correct),
                Back::Window(Window::Duplicates),
                Back::Window(Window::Relink),
                Back::Window(Window::SmartEditor),
                Back::Window(Window::FolderForm),
                Back::Window(Window::Dialog),
                Back::Sheet,
                Back::Keyboard,
                Back::QueueSelection,
                Back::Player,
                Back::Selection,
                Back::ListSearch,
                Back::Page,
                Back::FirstTab,
                Back::Leave,
            ]
        );
    }

    /// Songs are chosen in a playlist, and the playlist is deleted: its page goes, and
    /// so does the choosing. Back then acts on the page that is seen. (It ended the
    /// choosing in the list that was no more: nothing was seen to happen.)
    #[test]
    fn back_is_not_spent_on_a_list_that_is_not_seen() {
        let mut phone = Phone::new();
        phone.show_tab(Tab::Playlists);
        phone.push(Page::List(Nav::Playlist(7)));
        phone.selecting = Some(Nav::Playlist(7));
        phone.searching = Some(Nav::Playlist(7));
        assert!(phone.sees(phone.selecting.as_ref()));
        assert!(phone.sees(phone.searching.as_ref()));
        // Another playlist goes: nothing changes here.
        phone.keep_lists(|nav| *nav != Nav::Playlist(8));
        assert!(phone.sees(phone.selecting.as_ref()));
        // Another tab is shown, and this list is not seen.
        phone.tab = Tab::Library;
        assert!(!phone.sees(phone.selecting.as_ref()));
        phone.tab = Tab::Playlists;
        // The playlist itself goes.
        phone.keep_lists(|nav| *nav != Nav::Playlist(7));
        assert_eq!(phone.page(), None);
        assert!(!phone.sees(phone.selecting.as_ref()));
        assert_eq!((&phone.selecting, &phone.searching), (&None, &None));
    }

    const VIEWS: [PlayerView; 4] = [
        PlayerView::Cover,
        PlayerView::Meters,
        PlayerView::Lyrics,
        PlayerView::Queue,
    ];

    /// What the full player has below its bar in a window of this size.
    fn below_the_bar(width: f32, height: f32) -> Rect {
        Rect::from_min_max(pos2(0.0, 24.0 + HEADER), pos2(width, height - 16.0))
    }

    /// In a low window (the upper or lower half of an Android screen) the cover makes
    /// room for the controls. The words and the meters do not go with it: they are
    /// what the listener asked to see, and are there in a size that can be read.
    /// (They were given the place of the cover, which was none: the player showed
    /// its controls and nothing else, whichever of the two was asked for.)
    #[test]
    fn the_words_and_the_meters_are_seen_in_a_low_window() {
        for width in [320.0, 360.0, 412.0, 600.0, 840.0] {
            for height in (260..=900).step_by(10) {
                let body = below_the_bar(width, height as f32);
                for view in [PlayerView::Lyrics, PlayerView::Meters] {
                    let at = format!("{view:?} at {width} × {height}");
                    let PlayerLayout { art, controls } = player_layout(body, view);
                    assert!(body.contains_rect(art), "{at}: {art:?} in {body:?}");
                    // (What is left of it for the words: see `phone_lyrics`.)
                    let words = art.shrink2(vec2(16.0, 12.0));
                    assert!(words.width() >= 120.0, "{at}: {words:?}");
                    assert!(words.height() >= 80.0, "{at}: {words:?}");
                    let (Controls::All(rest) | Controls::Buttons(rest)) = controls else {
                        continue;
                    };
                    assert!(!art.intersects(rest), "{at}: {art:?} under {rest:?}");
                    assert!(rest.height() >= TRANSPORT, "{at}: {rest:?}");
                }
            }
        }
        // Half of an ordinary phone: the words, and the buttons below them.
        let half = player_layout(below_the_bar(360.0, 390.0), PlayerView::Lyrics);
        assert!(half.art.height() > 200.0, "{half:?}");
        assert!(matches!(half.controls, Controls::Buttons(_)), "{half:?}");
        // The cover still makes room for the controls there.
        let cover = player_layout(below_the_bar(360.0, 390.0), PlayerView::Cover);
        assert_eq!(cover.art.size(), egui::Vec2::ZERO);
        assert!(matches!(cover.controls, Controls::All(_)));
    }

    /// Where there is room for a cover, what is shown in its place has that place, and
    /// all of the controls are there.
    #[test]
    fn an_ordinary_screen_lays_out_every_view_as_the_cover() {
        // Upright, and on its side.
        for (width, height, side) in [(390.0, 844.0, 334.0), (844.0, 390.0, 272.0)] {
            let body = below_the_bar(width, height);
            let cover = player_layout(body, PlayerView::Cover);
            assert_eq!(cover.art.size(), egui::Vec2::splat(side));
            assert!(body.contains_rect(cover.art));
            let Controls::All(column) = cover.controls else {
                panic!("the controls are cut: {cover:?}");
            };
            assert!(!column.intersects(cover.art));
            assert!(column.width() >= CONTROLS_MIN_WIDTH);
            for view in VIEWS {
                assert_eq!(player_layout(body, view), cover, "{view:?}");
            }
        }
        assert!(
            below_the_bar(390.0, 844.0).height() - CONTROLS > 334.0,
            "the controls have all of their height below the cover"
        );
    }

    /// The dials stand beside each other as wide as the deck lets them, and in a deck
    /// that is low they are smaller rather than cut off at its end.
    #[test]
    fn the_dials_fit_the_deck_they_are_in() {
        // The square deck of an ordinary screen: half of its width each.
        assert_eq!(dial_width(vec2(310.0, 310.0), 10.0, 36.0), 150.0);
        for height in (86..400).step_by(7) {
            let deck = vec2(304.0, height as f32);
            for below in [0.0, 36.0] {
                let width = dial_width(deck, 10.0, below);
                assert!(width >= 60.0, "{deck:?}: {width}");
                assert!(2.0 * width + 10.0 <= deck.x, "{deck:?}: {width}");
                let tall = width / meter::DIAL_ASPECT;
                assert!(tall + below <= deck.y + 0.01, "{deck:?}: {tall}");
            }
        }
    }

    /// The lines of a song's sheet on the screen of a phone, from the top of the screen.
    struct SheetLines {
        ctx: egui::Context,
        time: f64,
        /// Where the first line began in the last pass.
        top: f32,
    }

    impl SheetLines {
        fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                time: 0.0,
                top: 0.0,
            }
        }

        /// One pass with these events: the line that was tapped in it.
        fn pass(
            &mut self,
            events: Vec<egui::Event>,
            lines: &[SongLine],
            now: &SongNow,
        ) -> Option<SongLine> {
            self.time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 1000.0))),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let top = &mut self.top;
            let mut tapped = None;
            let mut output = self.ctx.run_ui(input, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                *top = ui.cursor().top();
                tapped = song_sheet_lines(ui, &crate::i18n::EN, lines, now);
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            tapped
        }

        /// A finger goes down at `at` and up again: the line that takes it for a tap.
        fn tap(&mut self, at: egui::Pos2, lines: &[SongLine], now: &SongNow) -> Option<SongLine> {
            let finger = |pressed| {
                vec![
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::default(),
                    },
                ]
            };
            let down = self.pass(finger(true), lines, now);
            let up = self.pass(finger(false), lines, now);
            self.pass(vec![egui::Event::PointerGone], lines, now);
            down.or(up)
        }

        /// The middle of the place `line` had among `lines`, as they were drawn.
        fn place(&self, lines: &[SongLine], line: SongLine) -> egui::Pos2 {
            let index = lines.iter().position(|each| *each == line).unwrap();
            pos2(200.0, self.top + 52.0 * (index as f32 + 0.5))
        }
    }

    /// What a sheet drawn by `draw` is like on the screen of a phone: how tall its
    /// lines are together, and what a tap at `at` (counted from the top of the first
    /// line) is answered with.
    fn sheet_tapped<T>(at: f32, mut draw: impl FnMut(&mut Ui) -> Option<T>) -> (f32, Option<T>) {
        let ctx = egui::Context::default();
        let mut height = 0.0;
        let mut pass = |events: Vec<egui::Event>, time: f64| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 1000.0))),
                events,
                time: Some(time),
                ..Default::default()
            };
            let mut tapped = None;
            let mut top = 0.0;
            let mut output = ctx.run_ui(input, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                top = ui.cursor().top();
                tapped = draw(ui);
                height = ui.cursor().top() - top;
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            (top, tapped)
        };
        let (top, _) = pass(Vec::new(), 0.0);
        let finger = |pressed| {
            let at = pos2(200.0, top + at);
            vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                },
            ]
        };
        let (_, down) = pass(finger(true), 0.05);
        let (_, up) = pass(finger(false), 0.10);
        (height, down.or(up))
    }

    /// The sleep timer's sheet is up when the timer runs out (or is set from
    /// elsewhere): its lines stay where they are. The way to switch the timer off is
    /// a line of the sheet whether a timer runs or not, dimmed and answering nothing
    /// when none does. (It came and went: the sheet stands on the bottom of the
    /// screen, so every time above it moved by a line, "In 90 Minutes" to where "Off"
    /// had been under a finger that came to switch the timer off as it ran out.)
    #[test]
    fn the_lines_of_the_sleep_sheet_stay_put_when_the_timer_ends() {
        let s = &crate::i18n::EN;
        let sleep =
            |running: bool, at: f32| sheet_tapped(at, |ui| sleep_sheet_lines(ui, s, running));
        // Six lines of 52 points: five times and "Off", the last.
        let ninety = 52.0 * 4.5;
        let off = 52.0 * 5.5;
        assert_eq!(sleep(true, off), (52.0 * 6.0, Some(None)));
        assert_eq!(
            sleep(false, off),
            (52.0 * 6.0, None),
            "no timer to switch off"
        );
        for running in [true, false] {
            assert_eq!(
                sleep(running, ninety).1,
                Some(Some(90)),
                "running: {running}"
            );
            assert_eq!(
                sleep(running, 52.0 * 0.5).1,
                Some(Some(15)),
                "running: {running}"
            );
        }
    }

    /// The same of the rating sheet: the way to take the stars away is a line of it
    /// whether the song has stars or not (it answers nothing when it has none), so
    /// the stars above it do not move when the song's stars change under the sheet.
    #[test]
    fn the_lines_of_the_rating_sheet_stay_put_when_the_stars_change() {
        let s = &crate::i18n::EN;
        let rating =
            |current: u8, at: f32| sheet_tapped(at, |ui| rating_sheet_lines(ui, s, current));
        let (with_stars, _) = rating(3, 0.0);
        let (without, _) = rating(0, 0.0);
        assert_eq!(with_stars, without, "as tall with stars as without");
        // The last line takes the stars away from a song that has some.
        let none = with_stars - 26.0;
        assert_eq!(rating(3, none).1, Some(0));
        assert_eq!(rating(0, none).1, None);
        // (The stars themselves, in the middle of the sheet's width: the third.)
        assert_eq!(rating(0, 6.0 + 19.0).1, Some(3));
    }

    fn song_now() -> SongNow {
        SongNow {
            rating: "No Stars",
            favorite: false,
            playing: true,
            missing: false,
            artist: true,
            stop_after: false,
            section: "Repeat Section: Start Here (A)",
            repeating: false,
        }
    }

    /// The sheet of the song that plays is up when that song ends and the next one
    /// begins. Its lines stay where they are: a finger on its way to "Show in Songs"
    /// lands on that, not on "Remove from Queue" (which came to stand there when the
    /// four lines of the playing song went), and what takes the song out of the queue
    /// is where it was. The two lines that are about the song that plays answer
    /// nothing, now that this is not it.
    #[test]
    fn the_lines_of_a_songs_sheet_stay_put_when_another_song_begins() {
        // As the sheet came up: the playing song, reached in the queue.
        let lines = song_lines(SongFacts {
            playing: true,
            in_queue: true,
            artist: true,
            ..SongFacts::default()
        });
        let mut now = song_now();
        let mut sheet = SheetLines::new();
        sheet.pass(Vec::new(), &lines, &now);
        let in_songs = sheet.place(&lines, SongLine::ShowInSongs);
        let remove = sheet.place(&lines, SongLine::RemoveFromQueue);
        assert_eq!(
            sheet.tap(in_songs, &lines, &now),
            Some(SongLine::ShowInSongs)
        );
        assert_eq!(
            sheet.tap(remove, &lines, &now),
            Some(SongLine::RemoveFromQueue)
        );
        // The next song begins.
        now.playing = false;
        sheet.pass(Vec::new(), &lines, &now);
        assert_eq!(
            sheet.tap(in_songs, &lines, &now),
            Some(SongLine::ShowInSongs),
            "the line under the finger is the one that was there"
        );
        assert_eq!(
            sheet.tap(remove, &lines, &now),
            Some(SongLine::RemoveFromQueue)
        );
        for of_the_playing_song in [SongLine::StopAfter, SongLine::Section] {
            let at = sheet.place(&lines, of_the_playing_song);
            assert_eq!(sheet.tap(at, &lines, &now), None, "{of_the_playing_song:?}");
        }
        let sleep = sheet.place(&lines, SongLine::Sleep);
        assert_eq!(sheet.tap(sleep, &lines, &now), Some(SongLine::Sleep));
    }

    /// The other way round: the sheet of a song of the queue is up when that song
    /// begins to play. No line is put in above "Remove from Queue".
    #[test]
    fn the_lines_of_a_songs_sheet_stay_put_when_its_song_begins_to_play() {
        let lines = song_lines(SongFacts {
            in_queue: true,
            artist: true,
            ..SongFacts::default()
        });
        let mut now = SongNow {
            playing: false,
            ..song_now()
        };
        let mut sheet = SheetLines::new();
        sheet.pass(Vec::new(), &lines, &now);
        let remove = sheet.place(&lines, SongLine::RemoveFromQueue);
        let info = sheet.place(&lines, SongLine::Info);
        now.playing = true;
        sheet.pass(Vec::new(), &lines, &now);
        assert_eq!(
            sheet.tap(remove, &lines, &now),
            Some(SongLine::RemoveFromQueue)
        );
        assert_eq!(sheet.tap(info, &lines, &now), Some(SongLine::Info));
    }

    /// A line that came with the sheet and has lost its ground keeps its place and
    /// answers nothing: the way to link a missing song to a file, once its file is
    /// back; the way to its artist, once the library has no such page.
    #[test]
    fn a_line_whose_ground_is_gone_keeps_its_place_and_answers_nothing() {
        let lines = song_lines(SongFacts {
            missing: true,
            artist: true,
            ..SongFacts::default()
        });
        assert_eq!(lines[0], SongLine::Relink);
        let mut now = SongNow {
            playing: false,
            missing: true,
            ..song_now()
        };
        let mut sheet = SheetLines::new();
        sheet.pass(Vec::new(), &lines, &now);
        let relink = sheet.place(&lines, SongLine::Relink);
        let artist = sheet.place(&lines, SongLine::GoToArtist);
        let remove = sheet.place(&lines, SongLine::RemoveFromLibrary);
        assert_eq!(sheet.tap(relink, &lines, &now), Some(SongLine::Relink));
        assert_eq!(sheet.tap(artist, &lines, &now), Some(SongLine::GoToArtist));
        now.missing = false;
        now.artist = false;
        sheet.pass(Vec::new(), &lines, &now);
        assert_eq!(sheet.tap(relink, &lines, &now), None);
        assert_eq!(sheet.tap(artist, &lines, &now), None);
        assert_eq!(
            sheet.tap(remove, &lines, &now),
            Some(SongLine::RemoveFromLibrary)
        );
    }

    /// The lines of a song's sheet, in their order, for the songs the verification
    /// scripts tap them of (by their place, counted from the top or from the end).
    #[test]
    fn the_lines_of_a_songs_sheet_are_in_their_places() {
        use SongLine::*;
        // The song that plays, from the player's "more": fourteen lines, "Show in
        // Songs" the tenth.
        let playing = song_lines(SongFacts {
            playing: true,
            artist: true,
            ..SongFacts::default()
        });
        assert_eq!(
            playing,
            [
                PlayNext,
                Enqueue,
                PlaySimilar,
                AddToPlaylist,
                Rating,
                Favorite,
                GoToAlbum,
                GoToArtist,
                Info,
                ShowInSongs,
                StopAfter,
                Section,
                Sleep,
                RemoveFromLibrary,
            ]
        );
        // A song of a list where the phone has a file manager: what is known about it
        // is the third line from the end, taking it out of the library the last.
        let listed = song_lines(SongFacts {
            artist: true,
            file_manager: true,
            ..SongFacts::default()
        });
        assert_eq!(
            listed[listed.len() - 3..],
            [Info, ShowInFolder, RemoveFromLibrary]
        );
        // A missing song: first, the way to link it to a file. In a playlist the last
        // line takes it out of that, in the queue out of the queue.
        let missing = song_lines(SongFacts {
            missing: true,
            in_playlist: true,
            ..SongFacts::default()
        });
        assert_eq!(missing.first(), Some(&Relink));
        assert_eq!(missing.last(), Some(&RemoveFromPlaylist));
        assert!(!missing.contains(&GoToArtist));
        let queued = song_lines(SongFacts {
            in_queue: true,
            ..SongFacts::default()
        });
        assert_eq!(queued.last(), Some(&RemoveFromQueue));
        // A song of a media server, from the player's "more" and from the queue: what
        // is done to a song of the library (a playlist, stars, a heart, taking it out
        // of the library) is not offered for it. Each of those lines could only be
        // answered with "not for songs of the network".
        let server = SongFacts {
            remote: true,
            playing: true,
            artist: true,
            file_manager: true,
            ..SongFacts::default()
        };
        assert_eq!(
            song_lines(server),
            [
                PlayNext, Enqueue, GoToArtist, Info, StopAfter, Section, Sleep
            ]
        );
        let server_queued = song_lines(SongFacts {
            playing: false,
            in_queue: true,
            ..server
        });
        assert_eq!(
            server_queued,
            [PlayNext, Enqueue, GoToArtist, Info, RemoveFromQueue]
        );
    }

    /// A song of a media server plays without being in the library: its sheet does
    /// not offer to show it among the library's songs (the page would open on nothing),
    /// nor its album or its folder. What is about the song that plays is still there.
    #[test]
    fn the_sheet_of_a_song_of_a_media_server_leads_to_no_page_of_the_library() {
        use SongLine::*;
        let lines = song_lines(SongFacts {
            remote: true,
            playing: true,
            artist: true,
            in_queue: true,
            file_manager: true,
            ..SongFacts::default()
        });
        for of_the_library in [ShowInSongs, GoToAlbum, ShowInFolder] {
            assert!(!lines.contains(&of_the_library), "{of_the_library:?}");
        }
        assert_eq!(
            lines[lines.len() - 4..],
            [StopAfter, Section, Sleep, RemoveFromQueue]
        );
    }

    /// The phone with `page` open above the first page of `tab`, come to rest.
    fn phone_on(tab: Tab, page: &Page) -> Phone {
        let mut phone = Phone::new();
        phone.show_tab(tab);
        phone.push(page.clone());
        phone.transition = None;
        phone
    }

    /// A correction that is being made on the playback page of Settings is not lost
    /// by leaving that page: Back (the button, the system's, a pull from the edge)
    /// and the way to the tab's first page (a tap on the tab, the shortcut to
    /// Settings) leave the page where it is while the editor is open, and say so by
    /// their answer. (The page went, and what was not saved went with it, without a
    /// word.) Without an editor, and on every other page, they go as ever.
    #[test]
    fn the_page_of_a_correction_being_edited_is_not_left() {
        let playback = Page::Settings(SettingsPage::Playback);
        let editing = true;
        let mut phone = phone_on(Tab::Settings, &playback);
        assert!(!phone.go_back(0.0, editing), "Back");
        assert_eq!(phone.page(), Some(&playback));
        assert!(phone.transition.is_none(), "no page slides off");
        assert!(!phone.go_first(editing), "the tab's first page");
        assert_eq!(phone.page(), Some(&playback));
        assert!(phone.holds_settings());
        // A pull from the edge that was refused is let go: the page settles back.
        phone.back_dragging = true;
        phone.back_drag = 200.0;
        assert!(!phone.go_back(0.5, editing));
        assert!(!phone.back_dragging);
        assert_eq!(phone.page(), Some(&playback));

        // Nothing is being edited: the page goes.
        assert!(phone.go_back(0.0, false));
        assert_eq!(phone.page(), None);
        let mut phone = phone_on(Tab::Settings, &playback);
        assert!(phone.go_first(false));
        assert_eq!(phone.page(), None);

        // The other pages are not the editor's: of Settings, and of another tab while
        // the editor waits on its own (the pages of a tab stay when another is shown).
        let equalizer = Page::Settings(SettingsPage::Equalizer);
        let mut phone = phone_on(Tab::Settings, &equalizer);
        assert!(phone.go_back(0.0, editing));
        let mut phone = phone_on(Tab::Settings, &playback);
        phone.show_tab(Tab::Library);
        phone.push(Page::List(Nav::Albums));
        phone.push(Page::List(Nav::Album(7)));
        assert!(phone.go_back(0.0, editing));
        assert_eq!(phone.page(), Some(&Page::List(Nav::Albums)));
        assert!(phone.go_first(editing));
        assert_eq!(phone.page(), None);
        assert!(phone.holds_settings(), "the editor's page is still there");
    }

    /// A library whose artist is written "IU" by the songs of one album and "iu" by
    /// those of another: one artist, shown as "IU" (the spelling of its first song).
    fn an_artist_in_two_spellings() -> crate::library::LibrarySnapshot {
        let song = |id: TrackId, artist: &str, album: &str, album_key: u64| Track {
            artist: artist.into(),
            album: album.into(),
            album_key,
            ..crate::model::test_track(id)
        };
        let snapshot = crate::library::LibrarySnapshot::from_tracks(vec![
            song(1, "IU", "Palette", 10),
            song(2, "IU", "Palette", 10),
            song(3, "iu", "Real", 20),
        ]);
        let names: Vec<&str> = snapshot.artists().iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["IU"], "one artist, under the first spelling");
        snapshot
    }

    /// An artist's page reached under another spelling of the name than the library
    /// shows the artist by (an album of that spelling, a pin made when the library
    /// showed that one) is the artist's page: what its sheet plays is the artist's
    /// songs, and its pin is the artist's pin. (The songs were looked for letter by
    /// letter: "Play" did nothing, and "Pin" kept a second pin of the same artist.)
    #[test]
    fn an_artists_page_under_another_spelling_is_that_artists() {
        let snapshot = an_artist_in_two_spellings();
        assert_eq!(artist_songs(&snapshot, "IU"), [1, 2, 3]);
        assert_eq!(artist_songs(&snapshot, "iu"), [1, 2, 3]);
        assert_eq!(artist_songs(&snapshot, "Nobody"), [0; 0]);
        // The page is headed with the name the library shows the artist by.
        assert_eq!(artist_shown(&snapshot, "iu"), "IU");
        assert_eq!(artist_shown(&snapshot, "Nobody"), "Nobody");
        // The album written the other way leads to the page under the artist's name.
        let other = snapshot
            .albums()
            .iter()
            .find(|album| album.artist == "iu")
            .expect("the album of the other spelling");
        assert_eq!(
            album_artist_page(&snapshot, other).as_deref(),
            Some("IU"),
            "the page the album leads to"
        );
        // One pin, whichever spelling it is asked for under: pinned is pinned.
        let pin = |name: &str| super::super::shown_pin(&snapshot, &Pin::Artist(name.into()));
        assert_eq!(pin("iu"), Pin::Artist("IU".into()));
        assert_eq!(pin("IU"), Pin::Artist("IU".into()));
        // (An artist the library does not have keeps the name it was pinned under.)
        assert_eq!(pin("Nobody"), Pin::Artist("Nobody".into()));
        // As "Unpin" does it (`Action::TogglePin`): a pin kept under the one spelling
        // goes when the artist is unpinned under the other, and no second one comes.
        let mut pinned = vec![Pin::Artist("iu".into()), Pin::Genre("Jazz".into())];
        super::super::restate_pins(&mut pinned, |each| super::super::shown_pin(&snapshot, each));
        super::super::toggle_pin(&mut pinned, pin("IU"), |_| true);
        assert_eq!(pinned, [Pin::Genre("Jazz".into())]);
    }

    /// The title of the song that plays, in the player: what a screen reader is told
    /// can be pressed there, the texts it is told of, and whether a tap on the title
    /// asks for the album.
    fn title_in_the_player(track: &Track) -> (Vec<String>, Vec<String>, bool) {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let at = Rect::from_min_size(pos2(20.0, 100.0), vec2(300.0, 52.0));
        let finger = |pressed| {
            vec![
                egui::Event::PointerMoved(at.center()),
                egui::Event::PointerButton {
                    pos: at.center(),
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                },
            ]
        };
        let (mut buttons, mut texts) = (Vec::new(), Vec::new());
        let mut to_album = false;
        for (pass, events) in [Vec::new(), finger(true), finger(false)]
            .into_iter()
            .enumerate()
        {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 800.0))),
                events,
                time: Some(pass as f64 * 0.05),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                to_album |= player_title(ui, &crate::i18n::EN, at, Some(track));
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            let update = output
                .platform_output
                .accesskit_update
                .take()
                .expect("an accessibility tree");
            let said = |role: egui::accesskit::Role| -> Vec<String> {
                let mut words: Vec<(f64, String)> = update
                    .nodes
                    .iter()
                    .filter(|(_, node)| node.role() == role)
                    .filter_map(|(_, node)| {
                        let words = node.label().or(node.value())?.to_string();
                        Some((node.bounds()?.y0, words))
                    })
                    .collect();
                // (The tree names its nodes in no order: from the top of the screen.)
                words.sort_by(|a, b| a.0.total_cmp(&b.0));
                words.into_iter().map(|(_, words)| words).collect()
            };
            buttons = said(egui::accesskit::Role::Button);
            texts = said(egui::accesskit::Role::Label);
        }
        (buttons, texts, to_album)
    }

    /// The title of the song that plays leads to its album. Not that of a song of a
    /// media server, which is in no album of the library: nothing there is told as
    /// something to press, only what plays is, and a tap on it opens no page.
    #[test]
    fn the_title_of_a_song_of_a_media_server_leads_to_no_album() {
        let own = crate::model::test_track(3);
        let (buttons, texts, to_album) = title_in_the_player(&own);
        assert_eq!(buttons, ["Song 3, Artist — Album. Go to Album"]);
        assert_eq!(texts, ["Song 3", "Artist — Album"]);
        assert!(to_album);
        let server = crate::model::test_track(-3);
        assert!(!in_library(&server));
        let (buttons, texts, to_album) = title_in_the_player(&server);
        assert_eq!(buttons, [""; 0]);
        assert_eq!(texts, ["Song -3", "Artist — Album"]);
        assert!(!to_album);
    }

    /// What a screen reader is told of the thing called `words` after a pass: what it
    /// is, and how it stands (ticked or on; `None` for what is neither).
    fn told(output: &egui::FullOutput, words: &str) -> (egui::accesskit::Role, Option<bool>) {
        let update = output
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("an accessibility tree");
        update
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(words))
            .map(|(_, node)| {
                let stands = node
                    .toggled()
                    .map(|toggled| toggled == egui::accesskit::Toggled::True);
                (node.role(), stands)
            })
            .unwrap_or_else(|| panic!("nothing is called {words:?}"))
    }

    /// One pass of a UI that a screen reader listens to.
    fn heard(draw: impl FnMut(&mut Ui)) -> egui::FullOutput {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut output = ctx.run_ui(egui::RawInput::default(), draw);
        // (The font texture is not drawn anywhere here.)
        output.textures_delta.clear();
        output
    }

    /// While several songs are being chosen, a screen reader is told of every row
    /// whether it is chosen: the circle at its left says so to the eye only. Outside
    /// of that a row is something to press.
    #[test]
    fn a_row_tells_a_screen_reader_whether_it_is_chosen() {
        use egui::accesskit::Role;
        let rows = |choosing: bool| {
            heard(|ui| {
                virtual_rows(ui, "songs", 2, ROW, |ui, index| {
                    let response = row_response(ui, "song");
                    let title = ["First", "Second"][index];
                    song_row_info(&response, title, choosing.then_some(index == 1));
                });
            })
        };
        let choosing = rows(true);
        assert_eq!(told(&choosing, "First"), (Role::CheckBox, Some(false)));
        assert_eq!(told(&choosing, "Second"), (Role::CheckBox, Some(true)));
        let playing = rows(false);
        assert_eq!(told(&playing, "First"), (Role::Button, None));
        assert_eq!(told(&playing, "Second"), (Role::Button, None));
    }

    /// "Stop After Current Song" in the sheet of the song that plays is a switch: a
    /// screen reader is told so, and whether it is on (it was told by its colour
    /// alone). The lines beside it are things to do: the step of marking a section
    /// says in its own words what it does next.
    #[test]
    fn the_switch_of_a_songs_sheet_tells_a_screen_reader_how_it_stands() {
        use egui::accesskit::Role;
        let lines = [SongLine::StopAfter, SongLine::Section, SongLine::Sleep];
        for on in [false, true] {
            let now = SongNow {
                stop_after: on,
                repeating: on,
                ..song_now()
            };
            let sheet = heard(|ui| {
                song_sheet_lines(ui, &crate::i18n::EN, &lines, &now);
            });
            assert_eq!(
                told(&sheet, "Stop After Current Song"),
                (Role::Switch, Some(on))
            );
            assert_eq!(told(&sheet, now.section), (Role::Button, None));
            assert_eq!(told(&sheet, "Sleep Timer"), (Role::Button, None));
        }
    }

    /// The words of a song on the screen of a phone, as the player shows them.
    struct Words {
        ctx: egui::Context,
        phone: Phone,
        time: f64,
    }

    impl Words {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            Self {
                ctx,
                phone: Phone::new(),
                time: 0.0,
            }
        }

        /// One pass with the words of `song`, `current` being the line that is sung:
        /// how far down the screen the line that says `line` stands (above the screen,
        /// less than nothing).
        fn pass(
            &mut self,
            events: Vec<egui::Event>,
            song: u64,
            lyrics: &crate::library::lyrics::Lyrics,
            current: Option<usize>,
            line: &str,
        ) -> f32 {
            self.time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 800.0))),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let phone = &mut self.phone;
            let mut output = self.ctx.run_ui(input, |ui| {
                phone.lyrics_words(ui, &crate::i18n::EN, song, lyrics, false, current);
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            let update = output
                .platform_output
                .accesskit_update
                .take()
                .expect("an accessibility tree");
            // (Every line of a text is told with where it stands.)
            update
                .nodes
                .iter()
                .find_map(|(_, node)| {
                    let words = node.value().or(node.label())?;
                    let bounds = node.bounds()?;
                    (words.trim_end() == line).then_some(bounds.y0 as f32)
                })
                .unwrap_or_else(|| panic!("no line says {line:?}"))
        }

        /// The words are pushed up by `by` points (with the wheel of a mouse, which
        /// moves them as a finger does), and come to rest.
        fn push_up(
            &mut self,
            by: f32,
            song: u64,
            lyrics: &crate::library::lyrics::Lyrics,
            current: Option<usize>,
            line: &str,
        ) -> f32 {
            let wheel = vec![
                egui::Event::PointerMoved(pos2(200.0, 400.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -by),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let mut at = self.pass(wheel, song, lyrics, current, line);
            for _ in 0..40 {
                at = self.pass(Vec::new(), song, lyrics, current, line);
            }
            at
        }
    }

    /// Words without time stamps: 300 lines, each beginning with `word`.
    fn plain_words(word: &str) -> crate::library::lyrics::Lyrics {
        let text: Vec<String> = (0..300).map(|line| format!("{word} {line}")).collect();
        crate::library::lyrics::Lyrics::from_text(&text.join("\n")).expect("words")
    }

    /// Words with time stamps: a line every ten seconds from 0:10 on.
    fn timed_words(word: &str) -> crate::library::lyrics::Lyrics {
        let text: Vec<String> = (0..300)
            .map(|line| {
                let at = 10 + line * 10;
                format!("[{:02}:{:02}.00]{word} {line}", at / 60, at % 60)
            })
            .collect();
        let lyrics = crate::library::lyrics::Lyrics::from_text(&text.join("\n")).expect("words");
        assert!(lyrics.timed.is_some(), "the stamps were read");
        lyrics
    }

    /// The words of the next song are shown from their beginning. (They stood where
    /// the words of the song before had been left: far down, where that song ended.
    /// Words without time stamps never came back up by themselves, and words with
    /// them only when their first line was sung.)
    #[test]
    fn the_words_of_the_next_song_are_shown_from_their_beginning() {
        let (first, second) = (plain_words("la"), plain_words("na"));
        let mut words = Words::new();
        let top = words.pass(Vec::new(), 1, &first, None, "la 0");
        // Read along to somewhere far down.
        let down = words.push_up(900.0, 1, &first, None, "la 0");
        assert!(
            down < top - 500.0,
            "the words were pushed up: {top} to {down}"
        );
        assert_eq!(
            words.pass(Vec::new(), 1, &first, None, "la 0"),
            down,
            "the same song keeps its place"
        );
        // The next entry of the queue begins to play.
        assert_eq!(
            words.pass(Vec::new(), 2, &second, None, "na 0"),
            top,
            "the words of the next song begin at the top"
        );
        // With time stamps, before the first line is sung.
        words.push_up(900.0, 2, &second, None, "na 0");
        let timed = timed_words("da");
        assert_eq!(words.pass(Vec::new(), 3, &timed, None, "da 0"), top);
        // The same song once more, as the next entry of the queue.
        words.push_up(900.0, 3, &timed, None, "da 0");
        assert_eq!(words.pass(Vec::new(), 4, &timed, None, "da 0"), top);
    }

    /// With time stamps the line that is sung is brought into view when it changes,
    /// in the words of the next song as in those of the song before.
    #[test]
    fn the_line_that_is_sung_is_brought_into_view() {
        let (first, second) = (timed_words("la"), timed_words("na"));
        let mut words = Words::new();
        let top = words.pass(Vec::new(), 1, &first, None, "la 0");
        // Line 200 is sung: it comes to the middle of the screen.
        let mut at = 0.0;
        for _ in 0..60 {
            at = words.pass(Vec::new(), 1, &first, Some(200), "la 200");
        }
        assert!((200.0..600.0).contains(&at), "line 200 stands at {at}");
        assert!(words.pass(Vec::new(), 1, &first, Some(200), "la 0") < top - 1000.0);
        // The next song begins in its seventh line (its entry was tapped there).
        for _ in 0..60 {
            at = words.pass(Vec::new(), 2, &second, Some(6), "na 6");
        }
        assert!((0.0..600.0).contains(&at), "line 6 stands at {at}");
    }

    /// A word of `text` that belongs to a desk: what is done there with a pointer, and
    /// what its system is called and asks.
    fn of_a_desk(text: &str) -> Option<&'static str> {
        [
            "클릭",
            "click",
            "Click",
            "macOS",
            "Finder",
            "시스템 설정",
            "System Settings",
        ]
        .into_iter()
        .find(|word| text.contains(word))
    }

    /// A list with nothing in it tells how something gets into it. On the phone
    /// screens that is not a right-click: it is the song's "more", which brings up
    /// what a right-click does on a desk. In Korean and in English.
    #[test]
    fn an_empty_list_of_a_phone_tells_what_a_finger_does() {
        use crate::i18n::{EN, KO};
        let listen_again = [
            Rediscover::Played,
            Rediscover::Added,
            Rediscover::MostPlayed,
            Rediscover::Forgotten,
        ];
        for s in [&KO, &EN] {
            for nav in [Nav::Favorites, Nav::Playlist(1)] {
                let words = |phone| {
                    OneumApp::empty_list_words(s, &nav, Rediscover::default(), false, phone)
                };
                let (_, title, hint) = words(true);
                assert_eq!(of_a_desk(hint), None, "{nav:?}: {hint}");
                assert!(hint.contains(s.phone_more), "{nav:?}: {hint}");
                // On a desk it is said as it was, under the same title.
                let (_, desk_title, desk_hint) = words(false);
                assert_eq!(title, desk_title);
                assert_ne!(hint, desk_hint);
            }
            // No other empty list of a phone speaks of a desk either.
            let lists = [
                Nav::Songs,
                Nav::Albums,
                Nav::Artists,
                Nav::Genres,
                Nav::Composers,
                Nav::Recent,
                Nav::Album(1),
                Nav::Artist("A".into()),
                Nav::Genre("G".into()),
                Nav::Composer("C".into()),
                Nav::Smart("S".into()),
                Nav::Folder(std::path::PathBuf::from("/music")),
            ];
            for nav in &lists {
                for rediscover in listen_again {
                    for searched in [false, true] {
                        let (_, title, hint) =
                            OneumApp::empty_list_words(s, nav, rediscover, searched, true);
                        assert!(!title.is_empty(), "{nav:?}");
                        assert_eq!(of_a_desk(title), None, "{nav:?}: {title}");
                        assert_eq!(of_a_desk(hint), None, "{nav:?}: {hint}");
                    }
                }
            }
        }
    }

    /// What is said about a scan (a folder that may not be read; nothing found for a
    /// long time) tells a phone what is done on a phone: not where macOS gives its
    /// consent, nor of a question macOS asks. A desk is told as before.
    #[test]
    fn the_notices_of_a_scan_tell_a_phone_what_is_done_on_a_phone() {
        use crate::i18n::{EN, KO};
        for s in [&KO, &EN] {
            for by_right in [false, true] {
                let denied = folder_denied_words(s, true, by_right);
                assert_eq!(of_a_desk(denied), None, "{denied}");
                assert_eq!(
                    folder_denied_words(s, false, by_right),
                    s.notice_folder_permission
                );
            }
            // (Where a right is given, and where a folder is linked: two things to do.)
            assert_ne!(
                folder_denied_words(s, true, true),
                folder_denied_words(s, true, false)
            );
            let waiting = scan_waiting_words(s, true);
            assert_eq!(of_a_desk(waiting), None, "{waiting}");
            assert_eq!(scan_waiting_words(s, false), s.scan_waiting_permission);
        }
    }

    /// "Find" shows the search tab and gives its field the keyboard: not behind a
    /// window (a form as little as a question) or a sheet, where what is typed would
    /// go to a field that is not seen.
    #[test]
    fn find_is_not_for_what_lies_behind_a_window_or_a_sheet() {
        for window in WINDOWS {
            assert!(with_window(window).covered(), "{window:?}");
        }
        let sheet = Shown {
            sheet: true,
            ..Shown::default()
        };
        assert!(sheet.covered());
        // The player and a page are what the search tab takes the place of.
        let free = Shown {
            player: true,
            page: true,
            selecting: true,
            ..Shown::default()
        };
        assert!(!free.covered());
    }
}
