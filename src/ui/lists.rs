//! The central area: song tables, album grid, artist list and their detail views.
use super::icons::Icon;
use super::{
    Action, ColumnKind, DragTracks, KeyPane, ListState, NameEntry, NameKind, NameLists, Nav,
    OneumApp, Row, RowsStamp, TYPEAHEAD_TIMEOUT, theme, widgets,
};
use crate::app::settings::SmartPlaylist;
use crate::i18n::format_time;
use crate::library::{Album, Library, LibrarySnapshot, PreparedQuery, SortKey, normalize};
use crate::model::Track;
use crate::model::TrackId;
use crate::playback::PlayState;
use eframe::egui::{self, Align, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};
use std::collections::{HashMap, HashSet};

const GRID_CELL: f32 = 172.0;
const GRID_ART: f32 = 148.0;
const GRID_ROW: f32 = 206.0;

#[derive(Clone, Copy, Default)]
struct TableOptions {
    track_no: bool,
    hide_album: bool,
    /// Rows are playlist items (keys are item ids) of this playlist.
    playlist: Option<i64>,
    /// Keep the given order unless the user sorts by a column.
    natural_order: bool,
    /// Row positions are playlist positions (false while a search filters the rows).
    reorderable: bool,
    /// How many songs there are and how long they play stands above the list, and there
    /// is no height to say it under the list again.
    told_above: bool,
}

/// What the "listen again" view shows: ways back into the library that do not start
/// from a name one already has in mind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub(super) enum Rediscover {
    /// What was played, most recent first.
    #[default]
    Played,
    /// What came into the library, newest first.
    Added,
    /// What has been played most.
    MostPlayed,
    /// What was played once and not for a long time since.
    Forgotten,
}

/// How many songs the "listen again" lists show at most.
const REDISCOVER_LIMIT: usize = 300;
/// A song counts as "not heard for a long time" after this many days.
const FORGOTTEN_AFTER_DAYS: i64 = 30;

/// The songs of a "listen again" list as indices into `tracks`, in the list's order.
/// `now` is the time in Unix seconds. ([`Rediscover::Played`] comes from the play
/// history instead, which also knows about repeats.)
pub(super) fn rediscover(
    tracks: &[std::sync::Arc<crate::model::Track>],
    mode: Rediscover,
    now: i64,
) -> Vec<u32> {
    let mut picked: Vec<u32> = (0..tracks.len() as u32)
        .filter(|&i| {
            let t = &tracks[i as usize];
            match mode {
                Rediscover::Played => false,
                Rediscover::Added => true,
                Rediscover::MostPlayed => t.play_count > 0,
                Rediscover::Forgotten => {
                    t.play_count > 0
                        && t.last_played_at
                            .is_some_and(|at| now - at >= FORGOTTEN_AFTER_DAYS * 86_400)
                }
            }
        })
        .collect();
    let track = |i: &u32| &tracks[*i as usize];
    match mode {
        Rediscover::Played => {}
        // Newest first; songs that came in together (one scan) by id, i.e. in the
        // order they were found.
        Rediscover::Added => {
            picked.sort_by_key(|i| (std::cmp::Reverse(track(i).added_at), track(i).id))
        }
        Rediscover::MostPlayed => picked.sort_by_key(|i| {
            (
                std::cmp::Reverse(track(i).play_count),
                std::cmp::Reverse(track(i).last_played_at),
                track(i).id,
            )
        }),
        // Longest ago first.
        Rediscover::Forgotten => picked.sort_by_key(|i| (track(i).last_played_at, track(i).id)),
    }
    picked.truncate(REDISCOVER_LIMIT);
    picked
}

/// The genres named in a genre tag ("Rock; Indie / Alternative"), as written.
pub(super) fn genres(tag: &str) -> impl Iterator<Item = &str> {
    tag.split([';', ',', '/', '|'])
        .map(str::trim)
        .filter(|genre| !genre.is_empty())
}

/// The names of `kind` that a song carries, as written.
fn names_of(track: &Track, kind: NameKind) -> Vec<&str> {
    match kind {
        NameKind::Genre => genres(&track.genre).collect(),
        NameKind::Composer => track.credits.as_deref().map_or_else(Vec::new, |credits| {
            credits.composers.iter().map(String::as_str).collect()
        }),
    }
}

/// The names of `kind` in the library with their song counts, by name. Spellings that
/// differ only in case, width or Unicode form are one name, shown as it was first met.
pub(super) fn name_entries(tracks: &[std::sync::Arc<Track>], kind: NameKind) -> Vec<NameEntry> {
    let mut found: HashMap<String, NameEntry> = HashMap::new();
    for track in tracks {
        // A song that has a name twice still counts once.
        let mut seen: Vec<String> = Vec::new();
        for name in names_of(track, kind) {
            let key = normalize(name);
            if seen.contains(&key) {
                continue;
            }
            found
                .entry(key.clone())
                .or_insert_with(|| NameEntry {
                    name: name.to_string(),
                    songs: 0,
                })
                .songs += 1;
            seen.push(key);
        }
    }
    let mut list: Vec<(String, NameEntry)> = found.into_iter().collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    list.into_iter().map(|(_, entry)| entry).collect()
}

impl NameLists {
    /// Makes the list the view `nav` is of, if it is a list of names and the library
    /// has changed since it was made.
    fn make_for(&mut self, nav: &Nav, tracks: &[std::sync::Arc<Track>], generation: u64) {
        let Some(kind) = nav.lists_names() else {
            return;
        };
        let list = match kind {
            NameKind::Genre => &mut self.genres,
            NameKind::Composer => &mut self.composers,
        };
        if list.generation != Some(generation) {
            list.entries = name_entries(tracks, kind);
            list.generation = Some(generation);
        }
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Lists that are not part of the library itself but that some views are made from.
#[derive(Clone, Copy)]
struct Lists<'a> {
    smart: &'a [SmartPlaylist],
    names: &'a NameLists,
}

fn build_rows(
    snap: &LibrarySnapshot,
    library: &Library,
    nav: &Nav,
    query: &str,
    sort: Option<(SortKey, bool)>,
    mode: Rediscover,
    lists: Lists<'_>,
) -> Vec<Row> {
    let Lists { smart, names } = lists;
    let q = LibrarySnapshot::prepare_query(query);
    let track_row = |idx: u32| Row {
        key: snap.tracks[idx as usize].id as u64,
        idx,
    };
    let matches = |idx: u32| q.is_empty() || snap.matches(idx, &q);
    // The saved search of a smart playlist: it may say its own order and number.
    let smart_query = match nav {
        Nav::Smart(name) => smart
            .iter()
            .find(|p| &p.name == name)
            .map(|p| PreparedQuery::new(&p.query)),
        _ => None,
    };
    let songs_named = |kind: NameKind, name: &str| -> Vec<Row> {
        let wanted = normalize(name.trim());
        (0..snap.len() as u32)
            .filter(|&i| {
                names_of(&snap.tracks[i as usize], kind)
                    .iter()
                    .any(|name| normalize(name) == wanted)
                    && matches(i)
            })
            .map(track_row)
            .collect()
    };
    let mut rows: Vec<Row> = match nav {
        Nav::Songs => {
            if q.is_empty() {
                (0..snap.len() as u32).map(track_row).collect()
            } else {
                snap.search(query).into_iter().map(track_row).collect()
            }
        }
        Nav::Favorites => (0..snap.len() as u32)
            .filter(|&i| snap.tracks[i as usize].favorite && matches(i))
            .map(track_row)
            .collect(),
        Nav::Recent if mode == Rediscover::Played => library
            .recent_plays(REDISCOVER_LIMIT)
            .into_iter()
            .filter_map(|id| snap.index_of(id))
            .filter(|&i| matches(i))
            .map(track_row)
            .collect(),
        Nav::Recent => rediscover(&snap.tracks, mode, unix_now())
            .into_iter()
            .filter(|&i| matches(i))
            .map(track_row)
            .collect(),
        Nav::Album(key) => snap
            .album_index(*key)
            .and_then(|i| snap.albums().get(i as usize))
            .map(|album| {
                album
                    .tracks
                    .iter()
                    .copied()
                    .filter(|&i| matches(i))
                    .map(track_row)
                    .collect()
            })
            .unwrap_or_default(),
        Nav::Genre(name) => songs_named(NameKind::Genre, name),
        Nav::Composer(name) => songs_named(NameKind::Composer, name),
        // Not a list of songs: nothing to build.
        Nav::Stats | Nav::Network => Vec::new(),
        Nav::Folder(folder) => {
            // In the order of the paths: the way the folders are laid out on disk.
            let mut indices: Vec<u32> = (0..snap.len() as u32)
                .filter(|&i| {
                    (folder.as_os_str().is_empty()
                        || snap.tracks[i as usize].path.starts_with(folder))
                        && matches(i)
                })
                .collect();
            indices.sort_by(|a, b| {
                snap.tracks[*a as usize]
                    .path
                    .cmp(&snap.tracks[*b as usize].path)
            });
            indices.into_iter().map(track_row).collect()
        }
        Nav::Smart(_) => smart_query
            .as_ref()
            .map(|saved| {
                snap.search_prepared(saved)
                    .into_iter()
                    .filter(|&i| matches(i))
                    .map(track_row)
                    .collect()
            })
            .unwrap_or_default(),
        Nav::Genres | Nav::Composers => {
            let wanted = normalize(query);
            nav.lists_names()
                .map_or(&[][..], |kind| names.of(kind))
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    let name = normalize(&entry.name);
                    wanted.split_whitespace().all(|term| name.contains(term))
                })
                .map(|(i, _)| Row {
                    key: i as u64,
                    idx: i as u32,
                })
                .collect()
        }
        Nav::Playlist(id) => library
            .playlist_items(*id)
            .into_iter()
            .filter_map(|item| {
                snap.index_of(item.track_id).map(|idx| Row {
                    key: item.item_id as u64,
                    idx,
                })
            })
            .filter(|row| matches(row.idx))
            .collect(),
        Nav::Albums => snap
            .albums()
            .iter()
            .enumerate()
            .filter(|(_, album)| q.is_empty() || album.tracks.iter().any(|&t| snap.matches(t, &q)))
            .map(|(i, album)| Row {
                key: album.key,
                idx: i as u32,
            })
            .collect(),
        Nav::Artists => snap
            .artists()
            .iter()
            .enumerate()
            .filter(|(_, artist)| {
                q.is_empty()
                    || artist.albums.iter().any(|&a| {
                        snap.albums()
                            .get(a as usize)
                            .is_some_and(|al| al.tracks.iter().any(|&t| snap.matches(t, &q)))
                    })
            })
            .map(|(i, _)| Row {
                key: i as u64,
                idx: i as u32,
            })
            .collect(),
        // (Found as the artist view groups its artists: the name may be any spelling
        // of the artist's, as a song, an album or a pin has it.)
        Nav::Artist(name) => snap
            .artist_named(name)
            .map(|artist| {
                // The artist's own albums, then those of others with a song that names
                // the artist.
                artist
                    .albums
                    .iter()
                    .chain(&artist.appears_on)
                    .filter_map(|&a| snap.albums().get(a as usize).map(|album| (a, album)))
                    // What is typed narrows the albums as it does in the list of all
                    // albums: to those with a song it finds.
                    .filter(|(_, album)| {
                        q.is_empty() || album.tracks.iter().any(|&t| snap.matches(t, &q))
                    })
                    .map(|(a, album)| Row {
                        key: album.key,
                        idx: a,
                    })
                    .collect()
            })
            .unwrap_or_default(),
    };

    let is_track_list = nav.lists_songs();
    let effective_sort = match (sort, nav) {
        // The order the user put the list in comes before any other.
        (Some(s), _) => Some(s),
        // Then the one the search that was typed asks for (`sort:plays`), then the
        // one a smart playlist's saved search gave its songs.
        (None, _) if q.order.is_some() => q.order,
        (None, Nav::Smart(_))
            if smart_query
                .as_ref()
                .is_some_and(|saved| saved.order.is_some()) =>
        {
            None
        }
        (None, Nav::Songs | Nav::Favorites | Nav::Genre(_) | Nav::Composer(_) | Nav::Smart(_)) => {
            Some((SortKey::Default, true))
        }
        _ => None,
    };
    let put_in_order = |rows: &mut Vec<Row>, key: SortKey, ascending: bool| {
        // Sort distinct track indices once, then order rows by rank (rows may repeat a track).
        let mut indices: Vec<u32> = rows.iter().map(|r| r.idx).collect();
        indices.sort_unstable();
        indices.dedup();
        snap.sort(&mut indices, key, ascending);
        let rank: HashMap<u32, usize> = indices
            .into_iter()
            .enumerate()
            .map(|(r, i)| (i, r))
            .collect();
        rows.sort_by_key(|r| rank.get(&r.idx).copied().unwrap_or(usize::MAX));
    };
    // No more songs than the search that was typed wants, counted in the order the
    // search itself names ("sort:plays limit:10": the ten most played), whatever
    // order the list is then shown in.
    let counted_first = is_track_list && q.limit.is_some() && q.order.is_some();
    if counted_first && let (Some((key, ascending)), Some(most)) = (q.order, q.limit) {
        put_in_order(&mut rows, key, ascending);
        rows.truncate(most);
    }
    // (Already in it, where the order shown is the search's own.)
    if is_track_list
        && let Some((key, ascending)) = effective_sort
        && !(counted_first && q.order == Some((key, ascending)))
    {
        put_in_order(&mut rows, key, ascending);
    }
    if is_track_list
        && !counted_first
        && let Some(most) = q.limit
    {
        rows.truncate(most);
    }
    rows
}

/// A folder inside the open folder view.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct FolderEntry {
    pub(super) name: String,
    pub(super) path: std::path::PathBuf,
    /// Songs in it, folders inside it included.
    pub(super) songs: usize,
}

/// The folders directly inside `folder` that hold songs, by name; for the empty path,
/// the music folders.
pub(super) fn folder_entries(
    tracks: &[std::sync::Arc<crate::model::Track>],
    folder: &std::path::Path,
    roots: &[std::path::PathBuf],
) -> Vec<FolderEntry> {
    if folder.as_os_str().is_empty() {
        return roots
            .iter()
            .map(|root| FolderEntry {
                name: root.file_name().map_or_else(
                    || root.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                ),
                path: root.clone(),
                songs: tracks.iter().filter(|t| t.path.starts_with(root)).count(),
            })
            .collect();
    }
    let mut counts: HashMap<std::ffi::OsString, usize> = HashMap::new();
    for track in tracks {
        // A sheet's tracks are in the sheet's folder (not in a folder named after it).
        let file = track.file();
        let Ok(rest) = file.strip_prefix(folder) else {
            continue;
        };
        let mut parts = rest.components();
        if let (Some(first), Some(_)) = (parts.next(), parts.next()) {
            *counts.entry(first.as_os_str().to_os_string()).or_default() += 1;
        }
    }
    let mut entries: Vec<FolderEntry> = counts
        .into_iter()
        .map(|(name, songs)| FolderEntry {
            name: name.to_string_lossy().into_owned(),
            path: folder.join(&name),
            songs,
        })
        .collect();
    entries.sort_by_key(|e| e.name.to_lowercase());
    entries
}

/// Title to show for an album. Untagged files have no album name; their folder name is
/// the best available description ("Unknown album" only if even that is missing).
pub(super) fn album_title<'a>(
    album: &'a Album,
    snap: &'a LibrarySnapshot,
    unknown: &'a str,
) -> &'a str {
    if !album.title.is_empty() {
        return &album.title;
    }
    album
        .tracks
        .first()
        .and_then(|&i| snap.tracks.get(i as usize))
        .and_then(|t| t.file().parent())
        .and_then(|folder| folder.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(unknown)
}

fn selected_tracks(snap: &LibrarySnapshot, rows: &[Row], selection: &HashSet<u64>) -> Vec<TrackId> {
    rows.iter()
        .filter(|r| selection.contains(&r.key))
        .map(|r| snap.tracks[r.idx as usize].id)
        .collect()
}

/// The songs a command acts on in a song list (`state`): those of its selected rows,
/// in the order they are shown, and the song of the row the keyboard is on (else the
/// first of them). `snapshot` is the library at `generation`: from rows that were
/// built from another state of it, nothing is read (see [`ListState::rows_as_of`]).
pub(super) fn songs_of_selection(
    snapshot: &LibrarySnapshot,
    generation: u64,
    state: &ListState,
) -> (Vec<TrackId>, Option<TrackId>) {
    let Some(rows) = state.rows_as_of(generation) else {
        return (Vec::new(), None);
    };
    let id_of = |row: &Row| snapshot.tracks.get(row.idx as usize).map(|t| t.id);
    let tracks: Vec<TrackId> = rows
        .iter()
        .filter(|r| state.selection.contains(&r.key))
        .filter_map(id_of)
        .collect();
    let focus = state
        .cursor
        .or(state.anchor)
        .and_then(|key| rows.iter().find(|r| r.key == key))
        .and_then(id_of)
        .or(tracks.first().copied());
    (tracks, focus)
}

/// The song of the row a song list's selection began at, while that row is selected:
/// the one the info panel shows. `snapshot` is the library at `generation` (as for
/// [`songs_of_selection`]).
pub(super) fn song_of_anchor(
    snapshot: &LibrarySnapshot,
    generation: u64,
    state: &ListState,
) -> Option<TrackId> {
    let key = state.anchor.filter(|a| state.selection.contains(a))?;
    let row = state
        .rows_as_of(generation)?
        .iter()
        .find(|r| r.key == key)?;
    snapshot.tracks.get(row.idx as usize).map(|t| t.id)
}

/// Keeps of a selection the rows that are still in the list: among `rows`, or, where
/// `unsearched` is given (songs are chosen on a phone, in a list that is searched for
/// more of them), in the list as it is without the search.
pub(super) fn keep_selected(
    selection: &mut HashSet<u64>,
    rows: &HashSet<u64>,
    unsearched: Option<&[Row]>,
) {
    match unsearched {
        Some(all) => {
            let all: HashSet<u64> = all.iter().map(|row| row.key).collect();
            selection.retain(|key| all.contains(key));
        }
        None => selection.retain(|key| rows.contains(key)),
    }
}

fn click_select(
    state_rows: &[Row],
    selection: &mut HashSet<u64>,
    anchor: &mut Option<u64>,
    cursor: &mut Option<u64>,
    index: usize,
    modifiers: egui::Modifiers,
) {
    let Some(row) = state_rows.get(index) else {
        return;
    };
    *cursor = Some(row.key);
    if modifiers.command {
        if !selection.remove(&row.key) {
            selection.insert(row.key);
        }
        *anchor = Some(row.key);
    } else if modifiers.shift {
        let from = anchor
            .and_then(|a| state_rows.iter().position(|r| r.key == a))
            .unwrap_or(index);
        let (lo, hi) = (from.min(index), from.max(index));
        selection.clear();
        selection.extend(state_rows[lo..=hi].iter().map(|r| r.key));
    } else {
        selection.clear();
        selection.insert(row.key);
        *anchor = Some(row.key);
    }
}

/// Where the keyboard's cursor is in the rows of `now`, having been at `cursor` in
/// those of `before`: at its row if that is still there, otherwise at the row that
/// has taken its place (the last one, if it was beyond the end).
fn cursor_after<R: RowKey>(before: &[R], now: &[R], cursor: Option<u64>) -> Option<u64> {
    let cursor = cursor?;
    if now.iter().any(|row| row.key() == cursor) {
        return Some(cursor);
    }
    let was_at = before.iter().position(|row| row.key() == cursor)?;
    now.get(was_at).or(now.last()).map(RowKey::key)
}

/// What becomes of the selection of a song list when the song that plays changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Follow {
    /// It was not on the song that played (or it is on several songs): as it is.
    Stay,
    /// It was the song that played, alone: now it is this row, of the song that plays.
    To(u64),
    /// It was the song that played, and the list does not have the one that plays now:
    /// nothing in it is selected any more, and the info shows what plays.
    LetGo,
}

/// Where the selection of `rows` goes when the song that plays changes from `from` to
/// `to` (`track_of`: the song of a row), the queue having gone `step` places on. Only a
/// selection of one row, of `from`, moves: several songs selected were chosen to be
/// something together, and another song was chosen for itself.
fn follow_selection(
    rows: &[Row],
    selection: &HashSet<u64>,
    track_of: impl Fn(&Row) -> Option<TrackId>,
    from: TrackId,
    to: TrackId,
    step: isize,
) -> Follow {
    let mut selected = selection.iter();
    let (Some(&key), None) = (selected.next(), selected.next()) else {
        return Follow::Stay;
    };
    let Some(at) = rows.iter().position(|row| row.key == key) else {
        return Follow::Stay;
    };
    // (The same song again is another copy of it when the queue went on: a playlist
    // that holds it twice in a row.)
    if (from == to && step == 0) || track_of(&rows[at]) != Some(from) {
        return Follow::Stay;
    }
    // Of a song that the list holds twice, the copy as many rows on as the queue went
    // places (a list that is played is the queue, in its order): the next one for the
    // next song, the one before for Previous, the first for a queue that starts over.
    // Where the queue is in another order (shuffled), the nearest copy to that place;
    // of two as near, the one further down.
    let wanted = at as isize + step;
    let found = rows
        .iter()
        .enumerate()
        .filter(|(i, row)| *i != at && track_of(row) == Some(to))
        .min_by_key(|(i, _)| {
            let i = *i as isize;
            ((i - wanted).abs(), i < wanted)
        });
    match found {
        Some((_, row)) => Follow::To(row.key),
        // No other copy of the same song: the row stays (it is the song that plays).
        None if from == to => Follow::Stay,
        None => Follow::LetGo,
    }
}

/// What [`find_as_typed`] made of the keys of a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Typed {
    /// Backspace was the letters' key: it is not "remove from the playlist".
    took_backspace: bool,
    /// The letters changed: they are forgotten a while after, in a pass that has to
    /// come for it.
    typing: bool,
    /// They found a song: its row is the one that is selected now.
    found: bool,
}

/// Typing letters selects the first song of `state` whose title starts with them (or,
/// failing that, contains them). The letters accumulate while typing continues, and
/// Backspace takes the last one back. `typed` are the letters of this pass,
/// `backspaces` how often Backspace was pressed in it, `now` its time; `title_of`
/// gives the title of a row's song.
fn find_as_typed<'a>(
    state: &mut ListState,
    typed: &str,
    backspaces: usize,
    now: std::time::Instant,
    title_of: impl Fn(&Row) -> &'a str,
) -> Typed {
    let fresh = state
        .typeahead_at
        .is_some_and(|at| now.duration_since(at) < TYPEAHEAD_TIMEOUT);
    if !fresh {
        state.typeahead.clear();
    }
    // Right after letters, Backspace is their key, also once it has taken the last
    // of them back: held down a little too long, it does not go on to take the song
    // that was found out of the playlist.
    let took_backspace = fresh && backspaces > 0;
    let mut taken_back = false;
    if took_backspace {
        for _ in 0..backspaces {
            taken_back |= state.typeahead.pop().is_some();
        }
    }
    // A leading space is play/pause, not the start of a title.
    let typed = if state.typeahead.is_empty() {
        typed.trim_start()
    } else {
        typed
    };
    if typed.is_empty() && !took_backspace {
        return Typed::default();
    }
    state.typeahead.push_str(typed);
    state.typeahead_at = Some(now);
    let made = Typed {
        took_backspace,
        typing: true,
        found: false,
    };
    // (No letters left, or none changed: what is selected stays.)
    if state.typeahead.is_empty() || (typed.is_empty() && !taken_back) {
        return made;
    }
    // Korean letters arrive as the keys that were pressed (nothing puts them
    // together into syllables where no field is typed into): the titles are
    // compared in that form then. `ㅎㅏㄴ` finds `한여름`.
    let korean = crate::library::has_hangul(&state.typeahead);
    let form = |text: &str| -> String {
        if korean {
            crate::library::typed_keys(text)
        } else {
            text.to_lowercase()
        }
    };
    let needle = form(&state.typeahead);
    if state
        .typeahead_forms
        .as_ref()
        .is_none_or(|(made_korean, _)| *made_korean != korean)
    {
        let forms = state.rows.iter().map(|row| form(title_of(row))).collect();
        state.typeahead_forms = Some((korean, forms));
    }
    let forms = state
        .typeahead_forms
        .as_ref()
        .map_or(&[][..], |(_, forms)| forms.as_slice());
    let found = forms
        .iter()
        .position(|title| title.starts_with(&needle))
        .or_else(|| forms.iter().position(|title| title.contains(&needle)));
    if let Some(index) = found {
        let key = state.rows[index].key;
        state.selection.clear();
        state.selection.insert(key);
        state.anchor = Some(key);
        state.cursor = Some(key);
        state.scroll_to = Some(index);
    }
    Typed {
        found: found.is_some(),
        ..made
    }
}

/// Where the rows that are `moved` go when they are dropped before the row at `target`:
/// its index in the list with them taken out.
pub(super) fn index_without<T>(rows: &[T], target: usize, moved: impl Fn(&T) -> bool) -> usize {
    let target = target.min(rows.len());
    target - rows[..target].iter().filter(|row| moved(row)).count()
}

/// Whether what is asked for now (`query`, `sort`, and `again`: which of the lists of
/// Listen Again) is another list than the one the rows were `built` for, not the same
/// one after a change of the library.
fn is_another_list(
    built: &RowsStamp,
    query: &str,
    sort: Option<(SortKey, bool)>,
    again: Option<Rediscover>,
) -> bool {
    let (_, _, was_query, was_sort, was_again) = built;
    was_query != query || *was_sort != sort || *was_again != again
}

/// What a row of a list is told apart by.
trait RowKey {
    fn key(&self) -> u64;
}

impl RowKey for Row {
    fn key(&self) -> u64 {
        self.key
    }
}

/// A cursor movement in a list.
#[derive(Clone, Copy)]
enum Step {
    By(isize),
    First,
    Last,
}

impl OneumApp {
    /// The rows `nav` would show for `query`, without keeping them (the phone's search).
    pub(super) fn rows_for(&mut self, nav: &Nav, query: &str) -> Vec<Row> {
        self.names
            .make_for(nav, &self.snapshot.tracks, self.lib_generation);
        build_rows(
            &self.snapshot,
            &self.core.library,
            nav,
            query,
            None,
            self.rediscover,
            Lists {
                smart: &self.settings.smart_playlists,
                names: &self.names,
            },
        )
    }

    /// The song that plays went from `moved.from` to `moved.to`: in every song list
    /// whose one selected song was `from` when it did (and still is), the selection
    /// moves to the row of `to`, or is let go when the list does not have it (see
    /// [`follow_selection`]). The info panel shows the selected song, and then what
    /// plays: either way it follows the music. The list is not scrolled: the listener
    /// may be looking at another part of it.
    pub(super) fn follow_in_lists(&mut self, moved: &super::PlaybackMove) {
        for shown in &moved.lists {
            // (Not when another row was chosen since: of a song that no longer played.)
            if !self
                .views
                .get(&shown.nav)
                .is_some_and(|state| super::PlaybackMove::still_selected(shown, &state.selection))
            {
                continue;
            }
            // (Its rows as they are now: one not on screen may be older than the
            // library, and a row's song is found by its place in the library.)
            self.ensure_rows(&shown.nav);
            let snapshot = &self.snapshot;
            let Some(state) = self.views.get_mut(&shown.nav) else {
                continue;
            };
            let track_of = |row: &Row| snapshot.tracks.get(row.idx as usize).map(|t| t.id);
            let step = moved.step - shown.before;
            match follow_selection(
                &state.rows,
                &state.selection,
                track_of,
                shown.song,
                moved.to,
                step,
            ) {
                Follow::Stay => {}
                Follow::To(key) => {
                    state.selection = HashSet::from([key]);
                    state.anchor = Some(key);
                    state.cursor = Some(key);
                }
                // (The keyboard's place stays: the next arrow goes on from there.)
                Follow::LetGo => state.selection.clear(),
            }
        }
    }

    /// The songs a command of the menus acts on in the list that is shown (see
    /// [`songs_of_selection`]); none where what is shown is not a list of songs.
    ///
    /// The rows of a list are built when it is drawn, and a row names its song by its
    /// place in the library. What reads them elsewhere (this, [`Self::selected_song`],
    /// a dump for verification) may come before the list is drawn again: a command of
    /// the menus is carried out as soon as it comes, also while the window is hidden
    /// or shows the mini player and no list is drawn at all, and the info panel is
    /// laid out before the list. So the rows are made what they are for the library
    /// as it is now first.
    pub(super) fn selected_songs(&mut self) -> (Vec<TrackId>, Option<TrackId>) {
        if !self.nav.lists_songs() {
            return (Vec::new(), None);
        }
        let nav = self.nav.clone();
        self.ensure_rows(&nav);
        self.views.get(&nav).map_or((Vec::new(), None), |state| {
            songs_of_selection(&self.snapshot, self.lib_generation, state)
        })
    }

    /// The song that is selected in the list that is shown, for the info panel (see
    /// [`song_of_anchor`], and [`Self::selected_songs`] for the rows).
    pub(super) fn selected_song(&mut self) -> Option<TrackId> {
        if !self.nav.lists_songs() {
            return None;
        }
        let nav = self.nav.clone();
        self.ensure_rows(&nav);
        let state = self.views.get(&nav)?;
        song_of_anchor(&self.snapshot, self.lib_generation, state)
    }

    /// Rebuilds the row list of `nav` when the library, the query or the sort changed.
    pub(super) fn ensure_rows(&mut self, nav: &Nav) {
        let mode = self.rediscover;
        let extra = match nav {
            // The lists change with what is played, and with which of them is shown.
            Nav::Recent => self
                .player
                .current
                .map_or(0, |c| c.item_id)
                .wrapping_mul(4)
                .wrapping_add(mode as u64 + 1),
            // A smart playlist is its search: another search, other rows.
            Nav::Smart(name) => self
                .settings
                .smart_playlists
                .iter()
                .find(|p| &p.name == name)
                .map_or(1, |p| crate::library::fnv1a64(p.query.as_bytes()) | 1),
            _ => 0,
        };
        self.names
            .make_for(nav, &self.snapshot.tracks, self.lib_generation);
        let stamp_generation = self
            .lib_generation
            .wrapping_add(extra.wrapping_mul(0x9E37_79B9));
        let playlists_generation = self.playlists_generation;
        // (The lists of Listen Again share one view.)
        let again = (*nav == Nav::Recent).then_some(mode);
        let state = self.views.entry(nav.clone()).or_default();
        let current = state.built.as_ref().is_some_and(|(g, p, q, s, _)| {
            *g == stamp_generation
                && *p == playlists_generation
                && *q == state.query
                && *s == state.sort
        });
        if current {
            return;
        }
        // Another search, another order or another of the lists of Listen Again is
        // another list: it is shown from its top, not at the place the list before was
        // scrolled to (where egui would keep the offset, at the end of a shorter
        // list). A list that only changed with the library stays where it is.
        let asked_anew = state
            .built
            .as_ref()
            .is_some_and(|built| is_another_list(built, &state.query, state.sort, again));
        if asked_anew && state.scroll_to.is_none() {
            state.scroll_to = Some(0);
        }
        let build_started = std::time::Instant::now();
        let build = |query: &str| {
            build_rows(
                &self.snapshot,
                &self.core.library,
                nav,
                query,
                state.sort,
                mode,
                Lists {
                    smart: &self.settings.smart_playlists,
                    names: &self.names,
                },
            )
        };
        let rows = build(&state.query);
        // On a phone songs are chosen one search after another: what was chosen before
        // stays chosen while the search shows other songs. (On a desk a selection is
        // of rows that are seen: Delete acts on it.) The whole list is made once, not
        // again with every letter.
        let choosing = self.phone.chooses_in(nav);
        let same_list = state.built.as_ref().is_some_and(|(g, p, _, s, _)| {
            *g == stamp_generation && *p == playlists_generation && *s == state.sort
        });
        state.unsearched = (choosing && !state.query.is_empty()).then(|| {
            let known = state.unsearched.take().filter(|_| same_list);
            known.unwrap_or_else(|| build(""))
        });
        let keys: HashSet<u64> = rows.iter().map(|r| r.key).collect();
        keep_selected(&mut state.selection, &keys, state.unsearched.as_deref());
        if state.anchor.is_some_and(|a| !keys.contains(&a)) {
            state.anchor = None;
        }
        // The keyboard's place stays where it was when its row has gone (a song
        // taken out of the playlist, a file that is no more): at the row that is
        // there now. Left at a row that is no more, the next arrow key began at the
        // top of the list, or at its end.
        state.cursor = cursor_after(&state.rows, &rows, state.cursor);
        if state.scroll_to == Some(usize::MAX) {
            state.scroll_to = state
                .anchor
                .and_then(|a| rows.iter().position(|r| r.key == a));
        }
        state.total_ms = if matches!(
            nav,
            Nav::Albums | Nav::Artists | Nav::Artist(_) | Nav::Genres | Nav::Composers
        ) {
            0
        } else {
            rows.iter()
                .map(|r| self.snapshot.tracks[r.idx as usize].duration_ms)
                .sum()
        };
        state.rows = rows;
        state.rows_generation = Some(self.lib_generation);
        state.typeahead_forms = None;
        let build_ms = build_started.elapsed().as_secs_f64() * 1000.0;
        self.perf.last_rows_build_ms = build_ms;
        self.perf.max_rows_build_ms = self.perf.max_rows_build_ms.max(build_ms);
        state.built = Some((
            stamp_generation,
            playlists_generation,
            state.query.clone(),
            state.sort,
            again,
        ));
    }

    pub(super) fn central(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let nav = self.nav.clone();
        let library_empty = self.snapshot.is_empty() && self.core.library.roots().is_empty();
        // (A playlist can be there without music, and a media server of the network
        // does not need any.)
        if library_empty
            && !matches!(nav, Nav::Playlist(_) | Nav::Network)
            && !self.core.library.scan_status().running
        {
            self.empty_library(ui);
            return;
        }
        self.ensure_rows(&nav);
        match &nav {
            Nav::Songs => {
                self.track_list(ui, &nav, TableOptions::default(), actions);
            }
            Nav::Favorites => {
                self.view_title(ui, self.s().favorites, None);
                self.track_list(ui, &nav, TableOptions::default(), actions);
            }
            Nav::Recent => {
                let s = self.s();
                self.view_title(ui, s.recently_played, None);
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    widgets::segmented(
                        ui,
                        "rediscover",
                        &mut self.rediscover,
                        &[
                            (Rediscover::Played, s.rediscover_played),
                            (Rediscover::Added, s.rediscover_added),
                            (Rediscover::MostPlayed, s.rediscover_most),
                            (Rediscover::Forgotten, s.rediscover_forgotten),
                        ],
                    );
                });
                ui.add_space(6.0);
                self.ensure_rows(&nav);
                self.track_list(
                    ui,
                    &nav,
                    TableOptions {
                        natural_order: true,
                        ..Default::default()
                    },
                    actions,
                );
            }
            Nav::Playlist(id) => {
                let name = self
                    .playlists
                    .iter()
                    .find(|p| p.id == *id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                self.view_title(ui, &name, None);
                let options = TableOptions {
                    playlist: Some(*id),
                    natural_order: true,
                    ..Default::default()
                };
                self.track_list(ui, &nav, options, actions);
            }
            Nav::Genre(name) | Nav::Composer(name) => {
                let count = self.views.get(&nav).map_or(0, |state| state.rows.len());
                let summary = self.lang.song_count(count);
                self.view_title(ui, name, Some(&summary));
                self.track_list(ui, &nav, TableOptions::default(), actions);
            }
            Nav::Genres => {
                self.view_title(ui, self.s().genres, None);
                self.name_list_view(ui, &nav, NameKind::Genre, actions);
            }
            Nav::Composers => {
                self.view_title(ui, self.s().composers, None);
                self.name_list_view(ui, &nav, NameKind::Composer, actions);
            }
            Nav::Stats => self.stats_view(ui, actions),
            Nav::Network => self.network_view(ui, actions),
            Nav::Folder(folder) => {
                self.folder_header(ui, folder, actions);
                self.track_list(
                    ui,
                    &nav,
                    TableOptions {
                        natural_order: true,
                        ..Default::default()
                    },
                    actions,
                );
            }
            Nav::Smart(name) => {
                let query = self
                    .settings
                    .smart_playlists
                    .iter()
                    .find(|p| &p.name == name)
                    .map(|p| p.query.clone())
                    .unwrap_or_default();
                self.view_title(ui, name, Some(&query));
                self.track_list(ui, &nav, TableOptions::default(), actions);
            }
            Nav::Albums => self.album_grid(ui, &nav, actions),
            Nav::Album(key) => self.album_detail(ui, &nav, *key, actions),
            Nav::Artists => self.artist_list(ui, &nav, actions),
            Nav::Artist(name) => {
                // The artist the name is a spelling of, under the spelling the
                // library shows it by (the page's albums are found the same way).
                let snapshot = self.snapshot.clone();
                let artist = snapshot.artist_named(name);
                let summary = artist.map(|a| self.lang.artist_page_summary(a));
                let name = artist.map_or(name.as_str(), |a| a.name.as_str());
                let title = if name.is_empty() {
                    self.s().unknown_artist
                } else {
                    name
                };
                self.view_title(ui, title, summary.as_deref());
                self.album_grid(ui, &nav, actions);
            }
        }
    }

    pub(super) fn view_title(&self, ui: &mut Ui, title: &str, subtitle: Option<&str>) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(title).heading().strong()).truncate());
            if let Some(subtitle) = subtitle {
                ui.label(RichText::new(subtitle).color(theme::dim(ui)));
            }
        });
        ui.add_space(4.0);
    }

    fn empty_library(&mut self, ui: &mut Ui) {
        let s = self.s();
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.22).max(24.0));
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(64.0), Sense::hover());
            super::icons::paint(
                ui.painter(),
                rect,
                Icon::Note,
                theme::accent(ui.visuals().dark_mode),
            );
            ui.add_space(10.0);
            ui.label(
                RichText::new(s.empty_library_title)
                    .font(theme::semibold(22.0))
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label(RichText::new(s.empty_library_body).color(theme::dim(ui)));
            ui.add_space(18.0);
            let dark = ui.visuals().dark_mode;
            let ink = if dark {
                egui::Color32::from_rgb(0x14, 0x14, 0x18)
            } else {
                egui::Color32::WHITE
            };
            let button = egui::Button::new(
                RichText::new(s.add_music_folder)
                    .size(16.0)
                    .strong()
                    .color(ink),
            )
            .fill(theme::accent(dark))
            .min_size(egui::vec2(220.0, 44.0));
            if ui.add(button).clicked() {
                self.pick_folder();
            }
            ui.add_space(8.0);
            if ui.link(s.open_files).clicked() {
                self.pick_files();
            }
        });
    }

    pub(super) fn empty_list_message(&self, ui: &mut Ui, nav: &Nav, has_query: bool) {
        let (icon, title, body) =
            Self::empty_list_words(self.s(), nav, self.rediscover, has_query, self.phone_mode);
        widgets::empty_state(ui, icon, title, body);
    }

    /// What a list with nothing in it says: an icon, what is the matter, and what to
    /// do about it. On the phone screens (`phone`) that is something done with a
    /// finger: nothing is right-clicked there, a song's "more" brings up what a
    /// right-click does on a desk.
    pub(super) fn empty_list_words(
        s: &'static crate::i18n::Strings,
        nav: &Nav,
        rediscover: Rediscover,
        has_query: bool,
        phone: bool,
    ) -> (Icon, &'static str, &'static str) {
        if has_query {
            return (Icon::Search, s.empty_search, s.empty_search_hint);
        }
        match nav {
            Nav::Favorites if phone => {
                (Icon::Heart, s.empty_favorites, s.phone_empty_favorites_hint)
            }
            Nav::Playlist(_) if phone => {
                (Icon::Queue, s.empty_playlist, s.phone_empty_playlist_hint)
            }
            Nav::Favorites => (Icon::Heart, s.empty_favorites, s.empty_favorites_hint),
            Nav::Recent => match rediscover {
                Rediscover::Played | Rediscover::MostPlayed => (Icon::Note, s.empty_recent, ""),
                Rediscover::Added => (Icon::Note, s.empty_search, ""),
                Rediscover::Forgotten => (Icon::Clock, s.empty_forgotten, s.empty_forgotten_hint),
            },
            Nav::Playlist(_) => (Icon::Queue, s.empty_playlist, s.empty_playlist_hint),
            Nav::Genres => (Icon::Tag, s.empty_genres, s.empty_genres_hint),
            Nav::Composers => (
                NameKind::Composer.icon(),
                s.empty_composers,
                s.empty_composers_hint,
            ),
            Nav::Smart(_) => (Icon::Search, s.empty_search, s.smart_hint),
            Nav::Folder(_) => (Icon::Folder, s.empty_search, ""),
            _ => (Icon::Note, s.empty_search, ""),
        }
    }

    /// Arrow keys, Home/End, Page Up/Down, Return, ⌘A and Delete for the song list.
    ///
    /// The keys only belong to the list when nothing else has a claim on them: no text
    /// field (also not one that gives up focus with this very key press), no focused
    /// control, no dialog, and the list — not the queue — was clicked last.
    ///
    /// Returns whether a row was chosen with them, as with a click (see
    /// [`Self::chose_row`]).
    fn list_keys(
        &self,
        ui: &Ui,
        state: &mut ListState,
        options: TableOptions,
        actions: &mut Vec<Action>,
    ) -> bool {
        // (While a menu is open the keys are its own: moved under it, the selection
        // would be what the menu then acts on, another song than the one it is of.)
        if self.typing
            || self.widget_focused
            || ui.ctx().text_edit_focused()
            || self.key_pane != KeyPane::List
            || self.dialog.is_some()
            || self.form_open()
            || self.sheet_open()
            || egui::Popup::is_any_open(ui.ctx())
            || state.rows.is_empty()
        {
            return false;
        }
        // Edit ▸ Select All arrives as a key event carrying its own modifiers, so the
        // event is matched rather than the keyboard state.
        let select_all = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::A));
        let (step, enter, delete_key, backspaces, shift) = ui.input(|i| {
            let plain = !i.modifiers.command && !i.modifiers.alt;
            let page = 12isize;
            let step = if !plain {
                None
            } else if i.key_pressed(egui::Key::ArrowDown) {
                Some(Step::By(1))
            } else if i.key_pressed(egui::Key::ArrowUp) {
                Some(Step::By(-1))
            } else if i.key_pressed(egui::Key::PageDown) {
                Some(Step::By(page))
            } else if i.key_pressed(egui::Key::PageUp) {
                Some(Step::By(-page))
            } else if i.key_pressed(egui::Key::Home) {
                Some(Step::First)
            } else if i.key_pressed(egui::Key::End) {
                Some(Step::Last)
            } else {
                None
            };
            (
                step,
                // (Pressed, not held: the list is not started again and again. The
                // arrows and Delete are held to go on.)
                plain && self.key_presses.pressed(i, egui::Key::Enter),
                plain && i.key_pressed(egui::Key::Delete),
                if plain {
                    i.num_presses(egui::Key::Backspace)
                } else {
                    0
                },
                i.modifiers.shift,
            )
        });
        if select_all {
            state.selection = state.rows.iter().map(|r| r.key).collect();
        }
        // Backspace right after letters that were typed to find a song takes the last
        // of them back: it is not "remove from the playlist" then.
        let typed = self.typeahead(ui, state, backspaces);
        let delete = delete_key || (backspaces > 0 && !typed.took_backspace);
        let position =
            |rows: &[Row], key: Option<u64>| key.and_then(|k| rows.iter().position(|r| r.key == k));
        if let Some(step) = step {
            let last = state.rows.len() - 1;
            let cursor = position(&state.rows, state.cursor.or(state.anchor));
            let next = match (step, cursor) {
                (Step::First, _) => 0,
                (Step::Last, _) => last,
                (Step::By(n), Some(i)) => i.saturating_add_signed(n).min(last),
                (Step::By(n), None) if n > 0 => 0,
                (Step::By(_), None) => last,
            };
            let key = state.rows[next].key;
            if shift {
                // The range always spans from where the selection started to the cursor,
                // so it shrinks again when the cursor moves back.
                let from = position(&state.rows, state.anchor).unwrap_or(next);
                state.selection = state.rows[from.min(next)..=from.max(next)]
                    .iter()
                    .map(|r| r.key)
                    .collect();
                state.anchor.get_or_insert(key);
            } else {
                state.selection.clear();
                state.selection.insert(key);
                state.anchor = Some(key);
            }
            state.cursor = Some(key);
            state.scroll_to = Some(next);
        }
        if enter && let Some(index) = position(&state.rows, state.cursor.or(state.anchor)) {
            let tracks = state
                .rows
                .iter()
                .map(|r| self.snapshot.tracks[r.idx as usize].id)
                .collect();
            actions.push(Action::PlayTracks(tracks, index));
        }
        if delete
            && let Some(playlist) = options.playlist
            && !state.selection.is_empty()
        {
            actions.push(Action::RemoveFromPlaylist(
                playlist,
                state.selection.iter().map(|k| *k as i64).collect(),
            ));
        }
        select_all || step.is_some() || typed.found
    }

    /// Typing letters selects the first song whose title starts with them (see
    /// [`find_as_typed`]). `backspaces`: how often Backspace was pressed in this pass.
    fn typeahead(&self, ui: &Ui, state: &mut ListState, backspaces: usize) -> Typed {
        if egui::Popup::is_any_open(ui.ctx()) {
            return Typed::default();
        }
        let typed: String = ui.input(|i| {
            if i.modifiers.command || i.modifiers.ctrl || i.modifiers.alt {
                return String::new();
            }
            i.events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Text(text) => Some(text.as_str()),
                    // (Where the system does put Korean keys together for a window
                    // that has no field: what it then hands over.)
                    egui::Event::Ime(egui::ImeEvent::Commit(text)) => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        });
        let snapshot = &self.snapshot;
        let title_of = |row: &Row| snapshot.tracks[row.idx as usize].title.as_str();
        let now = std::time::Instant::now();
        let made = find_as_typed(state, &typed, backspaces, now, title_of);
        if made.typing {
            ui.ctx().request_repaint_after(TYPEAHEAD_TIMEOUT);
        }
        made
    }

    /// A row of the list `nav` was chosen, by a click or with a key: the list has the
    /// keys now, and the info panel follows the selection again.
    fn chose_row(&mut self, nav: &Nav) {
        self.key_pane = KeyPane::List;
        self.info_track = None;
        // Chosen now: it is not moved on with a song that changed before.
        if let Some(moved) = self.playback_moved.as_mut() {
            moved.chose_in(nav);
        }
    }

    fn track_list(
        &mut self,
        ui: &mut Ui,
        nav: &Nav,
        options: TableOptions,
        actions: &mut Vec<Action>,
    ) {
        let mut state = self.views.remove(nav).unwrap_or_default();
        if state.rows.is_empty() {
            self.empty_list_message(ui, nav, !state.query.is_empty());
            self.views.insert(nav.clone(), state);
            return;
        }
        if self.list_keys(ui, &mut state, options, actions) {
            self.chose_row(nav);
        }
        let this = &*self;
        let s = this.s();
        let snap = this.snapshot.clone();
        let current_track = this.player.current.map(|c| c.track_id);
        let is_playing = this.player.state == PlayState::Playing;
        let now = unix_now();
        // The optional columns that are switched on, in the order they are shown, and
        // all of them with their switches for the header's menu.
        let columns = this.settings.list_columns;
        let all_columns = [
            (ColumnKind::Year, s.col_year, columns.year),
            (ColumnKind::Genre, s.col_genre, columns.genre),
            (ColumnKind::Plays, s.col_plays, columns.plays),
            (ColumnKind::Rating, s.col_rating, columns.rating),
            (ColumnKind::Added, s.col_added, columns.added),
            (
                ColumnKind::LastPlayed,
                s.col_last_played,
                columns.last_played,
            ),
            (
                ColumnKind::Format,
                s.col_format,
                this.settings.show_format_column,
            ),
        ];
        let column_width = |kind: ColumnKind| match kind {
            ColumnKind::Year | ColumnKind::Plays => 46.0,
            ColumnKind::Genre => 110.0,
            ColumnKind::Rating => 74.0,
            ColumnKind::Added => 72.0,
            ColumnKind::LastPlayed => 84.0,
            ColumnKind::Format => 64.0,
        };
        let mut extras: Vec<ColumnKind> = all_columns
            .iter()
            .filter(|(_, _, on)| *on)
            .map(|(kind, _, _)| *kind)
            .collect();
        let scroll_to = state.scroll_to.take();
        let sort = state.sort;
        // Positions in a filtered playlist are not positions in the playlist.
        let menu_options = TableOptions {
            reorderable: state.query.trim().is_empty(),
            ..options
        };
        let mut row_clicked = false;
        let sortable = !options.natural_order || options.playlist.is_none();
        let accent = theme::accent(ui.visuals().dark_mode);
        let dim = theme::dim(ui);

        // Footer first so the table can use the remaining height. (Told above the list
        // is what all of it is, not what a search left of it or what is selected.)
        let told =
            options.told_above && state.query.trim().is_empty() && state.selection.len() <= 1;
        if !told {
            egui::Panel::bottom(("list-footer", nav.clone()))
                .show_separator_line(false)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut text = format!(
                            "{} · {}",
                            this.lang.song_count(state.rows.len()),
                            this.lang.total_time(state.total_ms)
                        );
                        if state.selection.len() > 1 {
                            text = format!(
                                "{} · {text}",
                                this.lang.selected_count(state.selection.len())
                            );
                        }
                        ui.label(RichText::new(text).small().color(dim));
                    });
                });
        }

        let ListState {
            rows,
            selection,
            anchor,
            cursor,
            ..
        } = &mut state;
        let rows: &[Row] = rows;
        // Column widths are derived from the available width every frame, so the table
        // always fits, also in a small window or next to the side panel.
        let base = 26.0 + 58.0 + if options.track_no { 32.0 } else { 0.0 };
        let spacing = ui.spacing().item_spacing.x;
        let room_for = |extras: &[ColumnKind]| {
            let column_count =
                4 + usize::from(options.track_no) + usize::from(!options.hide_album) + extras.len();
            let fixed = base + extras.iter().map(|k| column_width(*k)).sum::<f32>();
            let gaps = spacing * column_count as f32 + ui.spacing().scroll.bar_width + 6.0;
            ui.available_width() - fixed - gaps
        };
        // In a narrow window the optional columns give way, last one first, before the
        // title, artist and album become too narrow to read.
        while !extras.is_empty() && room_for(&extras) < 320.0 {
            extras.pop();
        }
        let flexible = room_for(&extras).max(180.0);
        let (title_w, artist_w, album_w) = if options.hide_album {
            (flexible * 0.62, flexible * 0.38, 0.0)
        } else {
            (flexible * 0.44, flexible * 0.26, flexible * 0.30)
        };
        let mut table = TableBuilder::new(ui)
            .id_salt(("tracks", nav.clone()))
            .striped(true)
            // Clickable, but not a tab stop per cell: a list of a few thousand cells
            // would swallow the Tab key. Rows are reached with the arrow keys instead.
            // Rows can be dragged to a playlist or the queue, and within a playlist.
            .sense(Sense::CLICK | Sense::DRAG)
            .cell_layout(Layout::left_to_right(Align::Center))
            .min_scrolled_height(0.0)
            .column(Column::exact(26.0));
        if options.track_no {
            table = table.column(Column::exact(32.0));
        }
        table = table.column(Column::exact(title_w).clip(true));
        table = table.column(Column::exact(artist_w).clip(true));
        if !options.hide_album {
            table = table.column(Column::exact(album_w).clip(true));
        }
        table = table.column(Column::exact(58.0));
        for kind in &extras {
            table = table.column(Column::exact(column_width(*kind)).clip(true));
        }
        if let Some(row) = scroll_to.filter(|r| *r < rows.len()) {
            table = table.scroll_to_row(row, None);
        }

        let header_cell =
            |ui: &mut Ui, text: &str, key: Option<SortKey>, actions: &mut Vec<Action>| {
                let arrow = match (sort, key) {
                    (Some((k, asc)), Some(key)) if k == key => {
                        if asc {
                            " ▲"
                        } else {
                            " ▼"
                        }
                    }
                    _ => "",
                };
                let label = RichText::new(format!("{text}{arrow}"))
                    .small()
                    .strong()
                    .color(dim);
                let response = ui.add(egui::Label::new(label).sense(Sense::click()).truncate());
                if let Some(key) = key.filter(|_| sortable)
                    && response.clicked()
                {
                    actions.push(Action::Sort(key));
                }
                // Right-click on any column title: which optional columns to show.
                egui::Popup::context_menu(&response)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.label(RichText::new(s.columns_menu).small().color(dim));
                        for (kind, name, on) in all_columns {
                            let mut shown = on;
                            // The menu stays open: several columns can be chosen in one go.
                            if ui.checkbox(&mut shown, name).changed() {
                                actions.push(Action::ToggleColumn(kind));
                            }
                        }
                    });
            };

        table
            .header(22.0, |mut header| {
                header.col(|_| {});
                if options.track_no {
                    header
                        .col(|ui| header_cell(ui, s.col_track_no, Some(SortKey::TrackNo), actions));
                }
                header.col(|ui| header_cell(ui, s.col_title, Some(SortKey::Title), actions));
                header.col(|ui| header_cell(ui, s.col_artist, Some(SortKey::Artist), actions));
                if !options.hide_album {
                    header.col(|ui| header_cell(ui, s.col_album, Some(SortKey::Album), actions));
                }
                header.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        header_cell(ui, s.col_duration, Some(SortKey::Duration), actions);
                    });
                });
                for kind in &extras {
                    let (name, key) = match kind {
                        ColumnKind::Year => (s.col_year, Some(SortKey::Year)),
                        ColumnKind::Genre => (s.col_genre, None),
                        ColumnKind::Plays => (s.col_plays, Some(SortKey::PlayCount)),
                        ColumnKind::Rating => (s.col_rating, Some(SortKey::Rating)),
                        ColumnKind::Added => (s.col_added, Some(SortKey::DateAdded)),
                        ColumnKind::LastPlayed => (s.col_last_played, Some(SortKey::LastPlayed)),
                        ColumnKind::Format => (s.col_format, Some(SortKey::Format)),
                    };
                    header.col(|ui| header_cell(ui, name, key, actions));
                }
            })
            .body(|body| {
                body.rows(theme::ROW_HEIGHT, rows.len(), |mut row| {
                    let index = row.index();
                    let Row { key, idx } = rows[index];
                    let track = &snap.tracks[idx as usize];
                    let selected = selection.contains(&key);
                    row.set_selected(selected);
                    let is_current = current_track == Some(track.id);
                    let text_color = |ui: &Ui| {
                        if !track.available {
                            dim
                        } else if is_current {
                            accent
                        } else {
                            ui.visuals().text_color()
                        }
                    };

                    row.col(|ui| {
                        let hovered_row = ui.ctx().pointer_hover_pos().is_some_and(|p| {
                            ui.max_rect().y_range().contains(p.y) && ui.clip_rect().contains(p)
                        });
                        if track.favorite || hovered_row {
                            let (icon, label) = if track.favorite {
                                (Icon::HeartFilled, s.remove_favorite)
                            } else {
                                (Icon::Heart, s.add_favorite)
                            };
                            if widgets::icon_button(ui, icon, label, 20.0, track.favorite).clicked()
                            {
                                actions.push(Action::SetFavorite(vec![track.id], !track.favorite));
                            }
                        }
                    });
                    if options.track_no {
                        row.col(|ui| {
                            let n = track.track_no.map(|n| n.to_string()).unwrap_or_default();
                            ui.label(RichText::new(n).color(dim));
                        });
                    }
                    row.col(|ui| {
                        if is_current {
                            let (rect, _) =
                                ui.allocate_exact_size(egui::Vec2::splat(12.0), Sense::hover());
                            let icon = if is_playing { Icon::Play } else { Icon::Pause };
                            super::icons::paint(ui.painter(), rect, icon, accent);
                        } else if !track.available {
                            let (rect, response) =
                                ui.allocate_exact_size(egui::Vec2::splat(13.0), Sense::hover());
                            super::icons::paint(ui.painter(), rect, Icon::Warning, dim);
                            response.on_hover_text(s.info_missing);
                        }
                        let mut title = RichText::new(&track.title).color(text_color(ui));
                        if is_current {
                            title = title.strong();
                        }
                        widgets::truncated(ui, title);
                    });
                    row.col(|ui| {
                        let artist = if track.artist.is_empty() {
                            s.unknown_artist
                        } else {
                            track.artist.as_str()
                        };
                        widgets::truncated(ui, RichText::new(artist).color(text_color(ui)));
                    });
                    if !options.hide_album {
                        row.col(|ui| {
                            widgets::truncated(
                                ui,
                                RichText::new(&track.album).color(text_color(ui)),
                            );
                        });
                    }
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add_space(6.0);
                            ui.label(RichText::new(format_time(track.duration_ms)).color(dim));
                        });
                    });
                    for kind in &extras {
                        row.col(|ui| {
                            if *kind == ColumnKind::Rating {
                                // Shown, not set, in the list: a click here is for the row.
                                if track.rating > 0 {
                                    widgets::stars(ui, track.rating, 11.0, None);
                                }
                                return;
                            }
                            let text = match kind {
                                ColumnKind::Year => {
                                    track.year.map(|y| y.to_string()).unwrap_or_default()
                                }
                                ColumnKind::Genre => track.genre.clone(),
                                ColumnKind::Plays => match track.play_count {
                                    0 => String::new(),
                                    n => n.to_string(),
                                },
                                ColumnKind::Rating => String::new(),
                                ColumnKind::Added => {
                                    this.lang.days_ago(now.saturating_sub(track.added_at))
                                }
                                ColumnKind::LastPlayed => track.last_played_at.map_or_else(
                                    || s.never.to_string(),
                                    |at| this.lang.days_ago(now.saturating_sub(at)),
                                ),
                                ColumnKind::Format => track.codec.clone(),
                            };
                            widgets::truncated(ui, RichText::new(text).small().color(dim));
                        });
                    }

                    let response = row.response();
                    if response.double_clicked() {
                        let tracks = rows
                            .iter()
                            .map(|r| snap.tracks[r.idx as usize].id)
                            .collect();
                        actions.push(Action::PlayTracks(tracks, index));
                    } else if response.clicked() {
                        let modifiers = response.ctx.input(|i| i.modifiers);
                        click_select(rows, selection, anchor, cursor, index, modifiers);
                    }
                    if response.clicked() || response.secondary_clicked() {
                        row_clicked = true;
                    }
                    if response.drag_started() {
                        // Dragging a row that is not selected drags just that row.
                        if !selection.contains(&key) {
                            selection.clear();
                            selection.insert(key);
                            *anchor = Some(key);
                            *cursor = Some(key);
                        }
                        let playlist_items = options.playlist.map(|id| {
                            let items = rows
                                .iter()
                                .filter(|r| selection.contains(&r.key))
                                .map(|r| r.key as i64)
                                .collect();
                            (id, items)
                        });
                        egui::DragAndDrop::set_payload(
                            &response.ctx,
                            DragTracks {
                                tracks: selected_tracks(&snap, rows, selection),
                                playlist_items,
                            },
                        );
                        row_clicked = true;
                    }
                    // Dropping rows of this playlist between two of its rows reorders it.
                    if let Some(playlist) = options.playlist.filter(|_| menu_options.reorderable)
                        && let Some(payload) = response.dnd_hover_payload::<DragTracks>()
                        && let Some((from, items)) = &payload.playlist_items
                        && *from == playlist
                        && let Some(pointer) = response.ctx.pointer_interact_pos()
                    {
                        let rect = response.rect;
                        let after = pointer.y > rect.center().y;
                        let y = if after { rect.bottom() } else { rect.top() };
                        response.ctx.layer_painter(response.layer_id).hline(
                            rect.x_range(),
                            y,
                            egui::Stroke::new(2.0, accent),
                        );
                        if response.ctx.input(|i| i.pointer.any_released()) {
                            // (Each row is looked up once, not compared with every
                            // item that is moved: there may be thousands of both.)
                            let moved: HashSet<i64> = items.iter().copied().collect();
                            let to = index_without(rows, index + usize::from(after), |r| {
                                moved.contains(&(r.key as i64))
                            });
                            actions.push(Action::MovePlaylistItems(playlist, items.clone(), to));
                            egui::DragAndDrop::clear_payload(&response.ctx);
                        }
                    }
                    if response.secondary_clicked() && !selection.contains(&key) {
                        selection.clear();
                        selection.insert(key);
                        *anchor = Some(key);
                        *cursor = Some(key);
                    }
                    // The menu is that of the song that was clicked. It stays open by
                    // the row's place, and the rows may change under it (in a first
                    // scan, in Listen Again, in an order by plays): when another song
                    // is at that place now, the menu goes away rather than act on it.
                    let menu_of = egui::Id::unique("oneum-song-menu-key");
                    if response.secondary_clicked() {
                        response.ctx.data_mut(|d| d.insert_temp(menu_of, key));
                    }
                    response.context_menu(|ui| {
                        if ui.ctx().data(|d| d.get_temp::<u64>(menu_of)) != Some(key) {
                            ui.close();
                            return;
                        }
                        this.track_menu(ui, rows, selection, index, menu_options, actions);
                    });
                });
            });
        if row_clicked {
            self.chose_row(nav);
        }
        self.views.insert(nav.clone(), state);
    }

    /// Context menu for the selected rows (`clicked` is the row under the pointer).
    fn track_menu(
        &self,
        ui: &mut Ui,
        rows: &[Row],
        selection: &HashSet<u64>,
        clicked: usize,
        options: TableOptions,
        actions: &mut Vec<Action>,
    ) {
        let reorderable = options.reorderable;
        let s = self.s();
        let snap = &self.snapshot;
        let mut tracks = selected_tracks(snap, rows, selection);
        let clicked_track = snap.tracks[rows[clicked].idx as usize].clone();
        if tracks.is_empty() {
            tracks.push(clicked_track.id);
        }
        ui.set_min_width(210.0);
        // A song whose file is gone: first, the way to link it to a file.
        if self.is_missing_song(clicked_track.id) {
            if ui.button(s.relink_song).clicked() {
                actions.push(Action::RelinkMissing(clicked_track.id));
                ui.close();
            }
            ui.separator();
        }
        if ui.button(s.play_now).clicked() {
            actions.push(Action::PlayTracks(tracks.clone(), 0));
            ui.close();
        }
        if ui.button(s.play_next).clicked() {
            actions.push(Action::PlayNext(tracks.clone()));
            ui.close();
        }
        if ui.button(s.add_to_queue).clicked() {
            actions.push(Action::Enqueue(tracks.clone()));
            ui.close();
        }
        ui.separator();
        // (Of one song, and of the library: what goes with a song of a media server is
        // not known.)
        if tracks.len() == 1
            && snap.get(clicked_track.id).is_some()
            && ui.button(s.play_similar).clicked()
        {
            actions.push(Action::PlaySimilar(clicked_track.id));
            ui.close();
        }
        ui.menu_button(s.add_to_playlist, |ui| {
            if ui.button(format!("{}…", s.new_playlist)).clicked() {
                actions.push(Action::NewPlaylistWith(tracks.clone()));
                ui.close();
            }
            if !self.playlists.is_empty() {
                ui.separator();
            }
            for playlist in &self.playlists {
                if ui.button(&playlist.name).clicked() {
                    actions.push(Action::AddToPlaylist(playlist.id, tracks.clone()));
                    ui.close();
                }
            }
        });
        let favorite = clicked_track.favorite;
        if ui
            .button(if favorite {
                s.remove_favorite
            } else {
                s.add_favorite
            })
            .clicked()
        {
            actions.push(Action::SetFavorite(tracks.clone(), !favorite));
            ui.close();
        }
        // Stars, for the songs that are chosen; the one the menu was opened on says
        // what they have.
        ui.menu_button(s.col_rating, |ui| {
            for stars in [5, 4, 3, 2, 1, 0] {
                let has = clicked_track.rating == stars;
                if ui.radio(has, self.rating_words(stars)).clicked() {
                    actions.push(Action::SetRating(tracks.clone(), stars));
                    ui.close();
                }
            }
        });
        ui.separator();
        // Where this song belongs: its album, and its artist as the artist view groups it.
        if ui.button(s.go_to_album).clicked() {
            actions.push(Action::Go(Nav::Album(clicked_track.album_key)));
            ui.close();
        }
        let grouped_under = if clicked_track.album_artist.is_empty() {
            &clicked_track.artist
        } else {
            &clicked_track.album_artist
        };
        let artist = snap
            .artist_named(grouped_under)
            .or_else(|| snap.artist_named(&clicked_track.artist))
            .map(|a| a.name.clone());
        if ui
            .add_enabled(artist.is_some(), egui::Button::new(s.go_to_artist))
            .clicked()
        {
            if let Some(name) = artist {
                actions.push(Action::Go(Nav::Artist(name)));
            }
            ui.close();
        }
        if ui.button(s.show_in_finder).clicked() {
            actions.push(Action::Reveal(clicked_track.id));
            ui.close();
        }
        if ui.button(s.song_info).clicked() {
            actions.push(Action::ShowInfo(clicked_track.id));
            ui.close();
        }
        // (Songs of the library: not of a media server.)
        if tracks.iter().all(|id| snap.get(*id).is_some()) && ui.button(s.menu_correct).clicked() {
            actions.push(Action::CorrectSongs(tracks.clone()));
            ui.close();
        }
        if let Some(playlist) = options.playlist {
            let items: Vec<i64> = rows
                .iter()
                .filter(|r| selection.contains(&r.key))
                .map(|r| r.key as i64)
                .collect();
            let first = rows
                .iter()
                .position(|r| selection.contains(&r.key))
                .unwrap_or(clicked);
            ui.separator();
            if ui
                .add_enabled(reorderable && first > 0, egui::Button::new(s.move_up))
                .clicked()
            {
                actions.push(Action::MovePlaylistItems(
                    playlist,
                    items.clone(),
                    first - 1,
                ));
                ui.close();
            }
            if ui
                .add_enabled(
                    reorderable && first + items.len() < rows.len(),
                    egui::Button::new(s.move_down),
                )
                .clicked()
            {
                actions.push(Action::MovePlaylistItems(
                    playlist,
                    items.clone(),
                    first + 1,
                ));
                ui.close();
            }
            if ui.button(s.remove_from_playlist).clicked() {
                actions.push(Action::RemoveFromPlaylist(playlist, items));
                ui.close();
            }
        }
        // Songs of the library, wherever their files are: one inside a music folder
        // stays out when the folder is scanned again (`Library::remove_tracks`). (This
        // was offered for individually opened files only, while such a song came back
        // with the next scan; the phone's sheet offered it for all, and they did.)
        let removable: Vec<TrackId> = tracks
            .iter()
            .copied()
            .filter(|id| snap.get(*id).is_some())
            .collect();
        if !removable.is_empty() && removable.len() == tracks.len() {
            ui.separator();
            if ui.button(s.remove_from_library).clicked() {
                actions.push(Action::RemoveFromLibrary(removable));
                ui.close();
            }
        }
    }

    fn album_grid(&mut self, ui: &mut Ui, nav: &Nav, actions: &mut Vec<Action>) {
        let mut state = self.views.remove(nav).unwrap_or_default();
        if state.rows.is_empty() {
            self.empty_list_message(ui, nav, !state.query.is_empty());
            self.views.insert(nav.clone(), state);
            return;
        }
        let s = self.s();
        let snap = self.snapshot.clone();
        let pinned = self.live_pins();
        let pinned = pinned.as_slice();
        let dim = theme::dim(ui);
        let columns = ((ui.available_width() / GRID_CELL).floor() as usize).max(1);
        let grid_rows = state.rows.len().div_ceil(columns);
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("albums", nav.clone()))
            .auto_shrink([false, false]);
        // (Asked for as for a list of rows: see `ensure_rows`.)
        if let Some(row) = state.scroll_to.take().filter(|row| *row < state.rows.len()) {
            let spacing = ui.spacing().item_spacing.y;
            area = area.vertical_scroll_offset((row / columns) as f32 * (GRID_ROW + spacing));
        }
        area.show_rows(ui, GRID_ROW, grid_rows, |ui, range| {
            for grid_row in range {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for column in 0..columns {
                        let Some(row) = state.rows.get(grid_row * columns + column) else {
                            break;
                        };
                        let Some(album) = snap.albums().get(row.idx as usize) else {
                            continue;
                        };
                        let (cell, response) = ui.allocate_exact_size(
                            egui::vec2(GRID_CELL, GRID_ROW),
                            Sense::click_and_drag(),
                        );
                        let title = album_title(album, &snap, s.unknown_album);
                        let artist = if album.artist.is_empty() {
                            s.unknown_artist
                        } else {
                            album.artist.as_str()
                        };
                        let name = format!("{title}, {artist}");
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Button, true, &name)
                        });
                        if !ui.is_rect_visible(cell) {
                            continue;
                        }
                        if response.hovered() || response.has_focus() {
                            ui.painter().rect_filled(
                                cell.shrink(2.0),
                                8.0,
                                ui.visuals().faint_bg_color,
                            );
                        }
                        let art_rect = egui::Rect::from_min_size(
                            cell.min + egui::vec2((GRID_CELL - GRID_ART) / 2.0, 8.0),
                            egui::Vec2::splat(GRID_ART),
                        );
                        let texture = self.art.get(album.art_id.as_deref(), false);
                        widgets::art(ui, art_rect, texture, 6.0);
                        let text_rect = egui::Rect::from_min_max(
                            egui::pos2(art_rect.left(), art_rect.bottom() + 6.0),
                            egui::pos2(art_rect.right(), cell.bottom() - 4.0),
                        );
                        let mut text_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(text_rect)
                                .layout(Layout::top_down(Align::Min)),
                        );
                        text_ui.spacing_mut().item_spacing.y = 1.0;
                        widgets::truncated(
                            &mut text_ui,
                            RichText::new(title).font(theme::semibold(13.0)).strong(),
                        );
                        widgets::truncated(&mut text_ui, RichText::new(artist).small().color(dim));
                        let album_tracks = || {
                            album
                                .tracks
                                .iter()
                                .map(|&i| snap.tracks[i as usize].id)
                                .collect::<Vec<_>>()
                        };
                        // A play button on the cover while pointing at the album:
                        // one click plays it, a click anywhere else opens it.
                        let play_rect = egui::Rect::from_min_size(
                            art_rect.right_bottom() - egui::vec2(40.0, 40.0),
                            egui::Vec2::splat(32.0),
                        );
                        let pointing = response.hovered() || response.has_focus();
                        let over_play = pointing
                            && ui
                                .ctx()
                                .pointer_hover_pos()
                                .is_some_and(|p| play_rect.contains(p));
                        if pointing {
                            let accent = theme::accent(ui.visuals().dark_mode);
                            let fill = if over_play {
                                accent
                            } else {
                                egui::Color32::from_black_alpha(150)
                            };
                            ui.painter().circle_filled(play_rect.center(), 16.0, fill);
                            super::icons::paint(
                                ui.painter(),
                                play_rect.shrink(9.0),
                                Icon::Play,
                                egui::Color32::WHITE,
                            );
                        }
                        // An album can be dragged to a playlist or the queue as well.
                        if response.drag_started() {
                            egui::DragAndDrop::set_payload(
                                ui.ctx(),
                                DragTracks {
                                    tracks: album_tracks(),
                                    playlist_items: None,
                                },
                            );
                        }
                        if response.clicked() {
                            if over_play {
                                actions.push(Action::PlayTracks(album_tracks(), 0));
                            } else {
                                actions.push(Action::Go(Nav::Album(album.key)));
                            }
                        }
                        if over_play {
                            response.clone().on_hover_text(s.play_album_hint);
                        }
                        // (The album's menu, as a song's is the song's: see the
                        // song table.)
                        let menu_of = egui::Id::unique("oneum-album-menu-key");
                        if response.secondary_clicked() {
                            response.ctx.data_mut(|d| d.insert_temp(menu_of, album.key));
                        }
                        response.context_menu(|ui| {
                            if ui.ctx().data(|d| d.get_temp::<u64>(menu_of)) != Some(album.key) {
                                ui.close();
                                return;
                            }
                            if ui.button(s.play_album).clicked() {
                                actions.push(Action::PlayTracks(album_tracks(), 0));
                                ui.close();
                            }
                            if ui.button(s.play_next).clicked() {
                                actions.push(Action::PlayNext(album_tracks()));
                                ui.close();
                            }
                            if ui.button(s.add_to_queue).clicked() {
                                actions.push(Action::Enqueue(album_tracks()));
                                ui.close();
                            }
                            ui.separator();
                            super::pin_menu_item(
                                ui,
                                s,
                                pinned,
                                crate::app::settings::Pin::Album(album.key),
                                actions,
                            );
                        });
                    }
                });
            }
        });
        self.views.insert(nav.clone(), state);
    }

    fn album_detail(&mut self, ui: &mut Ui, nav: &Nav, key: u64, actions: &mut Vec<Action>) {
        let s = self.s();
        let snap = self.snapshot.clone();
        let Some(album) = snap
            .album_index(key)
            .and_then(|i| snap.albums().get(i as usize))
        else {
            // The album disappeared (rescan): fall back to the grid.
            actions.push(Action::Go(Nav::Albums));
            return;
        };
        let dim = theme::dim(ui);
        // (In a low window, above the meters, a cover of the usual size left no room for
        // a single song. Under menus in the window, those of Windows, there was none for
        // the space around it either, nor for the line under the list.)
        let low = ui.available_height() < 346.0;
        ui.add_space(if low { 2.0 } else { 6.0 });
        let buttons = |ui: &mut Ui, actions: &mut Vec<Action>| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let tracks = || {
                album
                    .tracks
                    .iter()
                    .map(|&i| snap.tracks[i as usize].id)
                    .collect::<Vec<_>>()
            };
            if ui.button(format!("▶  {}", s.play_album)).clicked() {
                actions.push(Action::PlayTracks(tracks(), 0));
            }
            if ui.button(s.shuffle_album).clicked() {
                let mut shuffled = tracks();
                fastrand::shuffle(&mut shuffled);
                actions.push(Action::PlayTracks(shuffled, 0));
            }
            if ui.button(s.menu_correct).clicked() {
                actions.push(Action::CorrectSongs(tracks()));
            }
        };
        // (Beside a panel in a small window there is no room for them next to the
        // cover: the last of them ended out of sight. Under it they are then.)
        let below = ui.available_width() < 520.0;
        ui.horizontal(|ui| {
            let side = if low { 56.0 } else { 132.0 };
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(side), Sense::hover());
            let texture = self.art.get(album.art_id.as_deref(), true);
            widgets::art(ui, rect, texture, 8.0);
            ui.add_space(8.0);
            ui.vertical(|ui| {
                ui.add_space(if low { 2.0 } else { 14.0 });
                let title = album_title(album, &snap, s.unknown_album);
                ui.add(egui::Label::new(RichText::new(title).heading().strong()).truncate());
                let artist = if album.artist.is_empty() {
                    s.unknown_artist
                } else {
                    album.artist.as_str()
                };
                // "Various Artists" and the like have no artist page to go to. (The
                // page is the artist's the album's name for it is a spelling of.)
                let artist = |ui: &mut Ui, actions: &mut Vec<Action>| {
                    let artist = RichText::new(artist).size(15.0);
                    match snap.artist_named(&album.artist) {
                        None => {
                            ui.add(egui::Label::new(artist).truncate());
                        }
                        Some(page) => {
                            if ui.link(artist).clicked() {
                                actions.push(Action::Go(Nav::Artist(page.name.clone())));
                            }
                        }
                    }
                };
                let mut meta = Vec::new();
                if let Some(year) = album.year {
                    meta.push(year.to_string());
                }
                meta.push(self.lang.song_count(album.tracks.len()));
                meta.push(self.lang.total_time(album.duration_ms));
                let meta = RichText::new(meta.join(" · ")).color(dim);
                if low {
                    // (On one line: how long it is at its end, which has room always.)
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(meta);
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                artist(ui, actions);
                            });
                        });
                    });
                } else {
                    artist(ui, actions);
                    ui.label(meta);
                    ui.add_space(8.0);
                }
                if !below {
                    ui.horizontal(|ui| buttons(ui, actions));
                }
            });
        });
        if below {
            ui.add_space(if low { 0.0 } else { 6.0 });
            ui.horizontal_wrapped(|ui| buttons(ui, actions));
        }
        ui.add_space(if low { 2.0 } else { 8.0 });
        let options = TableOptions {
            track_no: true,
            hide_album: true,
            natural_order: true,
            told_above: low,
            ..Default::default()
        };
        self.track_list(ui, nav, options, actions);
    }

    /// The folders inside `folder`, made once for each state of the library. The two
    /// last ones are kept: while a phone's page slides over the one before, both are
    /// drawn in each frame, and one kept would be made anew for each in turn (every
    /// song of the library looked at, twice a frame).
    pub(super) fn folder_entries_of(
        &mut self,
        folder: &std::path::Path,
    ) -> std::sync::Arc<Vec<FolderEntry>> {
        let generation = self.lib_generation;
        let fits = |kept: &Option<(std::path::PathBuf, u64, std::sync::Arc<Vec<FolderEntry>>)>| {
            kept.as_ref()
                .is_some_and(|(of, made, _)| of == folder && *made == generation)
        };
        if !fits(&self.folder_children) {
            if fits(&self.folder_children_before) {
                std::mem::swap(&mut self.folder_children, &mut self.folder_children_before);
            } else {
                let roots: Vec<std::path::PathBuf> = self
                    .core
                    .library
                    .roots()
                    .into_iter()
                    .map(|r| r.path)
                    .collect();
                let entries =
                    std::sync::Arc::new(folder_entries(&self.snapshot.tracks, folder, &roots));
                self.folder_children_before =
                    self.folder_children
                        .replace((folder.to_path_buf(), generation, entries));
            }
        }
        self.folder_children
            .as_ref()
            .map_or_else(Default::default, |(_, _, entries)| {
                std::sync::Arc::clone(entries)
            })
    }

    /// The path of the open folder (each part leads there) and the folders inside it.
    fn folder_header(&mut self, ui: &mut Ui, folder: &std::path::Path, actions: &mut Vec<Action>) {
        let s = self.s();
        let entries = self.folder_entries_of(folder);
        let count = self
            .views
            .get(&Nav::Folder(folder.to_path_buf()))
            .map_or(0, |v| v.rows.len());
        // The path: "Folders › Music › Artist › Album", every part a way back.
        let roots: Vec<std::path::PathBuf> = self
            .core
            .library
            .roots()
            .into_iter()
            .map(|r| r.path)
            .collect();
        let root = roots.iter().find(|r| folder.starts_with(r)).cloned();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_space(4.0);
            let top = ui.add(
                egui::Label::new(RichText::new(s.folders).heading().strong()).sense(Sense::click()),
            );
            if top.clicked() {
                actions.push(Action::Go(Nav::Folder(std::path::PathBuf::new())));
            }
            if let Some(root) = &root {
                let mut at = root.clone();
                let mut parts = vec![(
                    root.file_name().map_or_else(
                        || root.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    ),
                    root.clone(),
                )];
                if let Ok(rest) = folder.strip_prefix(root) {
                    for part in rest.components() {
                        at = at.join(part);
                        parts.push((part.as_os_str().to_string_lossy().into_owned(), at.clone()));
                    }
                }
                for (name, path) in parts {
                    ui.label(RichText::new("›").heading().color(theme::dim(ui)));
                    let label = ui.add(
                        egui::Label::new(RichText::new(name).heading().strong())
                            .sense(Sense::click()),
                    );
                    if label.clicked() && path != folder {
                        actions.push(Action::Go(Nav::Folder(path)));
                    }
                }
            }
            ui.label(RichText::new(self.lang.song_count(count)).color(theme::dim(ui)));
        });
        if !entries.is_empty() {
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_salt(("subfolders", folder.to_path_buf()))
                .max_height(96.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.add_space(4.0);
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        for entry in entries.iter() {
                            let text = format!(
                                "{}  {}",
                                entry.name,
                                crate::i18n::group_digits(entry.songs)
                            );
                            let chip = ui
                                .add(
                                    egui::Button::new(RichText::new(text).size(12.5))
                                        .corner_radius(12.0)
                                        .min_size(egui::vec2(0.0, 24.0)),
                                )
                                .on_hover_text(s.subfolders);
                            if chip.clicked() {
                                actions.push(Action::Go(Nav::Folder(entry.path.clone())));
                            }
                        }
                    });
                });
        }
        ui.add_space(6.0);
    }

    /// The names of one kind (genres, composers), each with its songs.
    fn name_list_view(
        &mut self,
        ui: &mut Ui,
        nav: &Nav,
        kind: NameKind,
        actions: &mut Vec<Action>,
    ) {
        let mut state = self.views.remove(nav).unwrap_or_default();
        if state.rows.is_empty() {
            self.empty_list_message(ui, nav, !state.query.is_empty());
            self.views.insert(nav.clone(), state);
            return;
        }
        let s = self.s();
        let dim = theme::dim(ui);
        let lang = self.lang;
        let list = self.names.of(kind);
        let heading = match kind {
            NameKind::Genre => s.col_genre,
            NameKind::Composer => s.col_composer,
        };
        let pinned = &self.live_pins();
        // (Another search or order is shown from its top, as the songs are.)
        let scroll_to = state.scroll_to.take().filter(|row| *row < state.rows.len());
        let mut table = TableBuilder::new(ui);
        if let Some(row) = scroll_to {
            table = table.scroll_to_row(row, None);
        }
        table
            .id_salt(("names", kind))
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .min_scrolled_height(0.0)
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(120.0))
            .header(22.0, |mut header| {
                header.col(|ui| {
                    ui.label(RichText::new(heading).small().strong().color(dim));
                });
                header.col(|_| {});
            })
            .body(|body| {
                body.rows(theme::ROW_HEIGHT + 6.0, state.rows.len(), |mut row| {
                    let Some(entry) = list.get(state.rows[row.index()].idx as usize) else {
                        return;
                    };
                    row.col(|ui| {
                        ui.add_space(6.0);
                        let (mark, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(18.0), Sense::hover());
                        super::icons::paint(
                            ui.painter(),
                            mark,
                            kind.icon(),
                            theme::accent(ui.visuals().dark_mode),
                        );
                        widgets::truncated(
                            ui,
                            RichText::new(&entry.name)
                                .font(theme::semibold(13.0))
                                .strong(),
                        );
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(lang.song_count(entry.songs)).color(dim));
                    });
                    if row.response().clicked() {
                        actions.push(Action::Go(kind.nav_of(entry.name.clone())));
                    }
                    // (The menu stays open by the row's place; when another name has
                    // come to it, the menu goes rather than pin that one: see songs.)
                    let menu_of = egui::Id::unique("oneum-name-menu-key");
                    let response = row.response();
                    if response.secondary_clicked() {
                        response
                            .ctx
                            .data_mut(|d| d.insert_temp(menu_of, entry.name.clone()));
                    }
                    response.context_menu(|ui| {
                        if ui.ctx().data(|d| d.get_temp::<String>(menu_of)).as_deref()
                            != Some(entry.name.as_str())
                        {
                            ui.close();
                            return;
                        }
                        super::pin_menu_item(
                            ui,
                            s,
                            pinned,
                            kind.pin_of(entry.name.clone()),
                            actions,
                        );
                    });
                });
            });
        self.views.insert(nav.clone(), state);
    }

    fn artist_list(&mut self, ui: &mut Ui, nav: &Nav, actions: &mut Vec<Action>) {
        let mut state = self.views.remove(nav).unwrap_or_default();
        if state.rows.is_empty() {
            self.empty_list_message(ui, nav, !state.query.is_empty());
            self.views.insert(nav.clone(), state);
            return;
        }
        let s = self.s();
        let snap = self.snapshot.clone();
        let dim = theme::dim(ui);
        let lang = self.lang;
        let pinned = &self.live_pins();
        // (Another search or order is shown from its top, as the songs are.)
        let scroll_to = state.scroll_to.take().filter(|row| *row < state.rows.len());
        let mut table = TableBuilder::new(ui);
        if let Some(row) = scroll_to {
            table = table.scroll_to_row(row, None);
        }
        table
            .id_salt("artists")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .min_scrolled_height(0.0)
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(220.0))
            .header(22.0, |mut header| {
                header.col(|ui| {
                    ui.label(RichText::new(s.col_artist).small().strong().color(dim));
                });
                header.col(|_| {});
            })
            .body(|body| {
                body.rows(theme::ROW_HEIGHT + 6.0, state.rows.len(), |mut row| {
                    let Some(artist) = snap.artists().get(state.rows[row.index()].idx as usize)
                    else {
                        return;
                    };
                    row.col(|ui| {
                        ui.add_space(6.0);
                        let name = if artist.name.is_empty() {
                            s.unknown_artist
                        } else {
                            artist.name.as_str()
                        };
                        // A small monogram disc in place of an artist picture.
                        let (disc, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(22.0), Sense::hover());
                        if ui.is_rect_visible(disc) {
                            let accent = theme::accent(ui.visuals().dark_mode);
                            ui.painter().circle_filled(
                                disc.center(),
                                11.0,
                                accent.gamma_multiply(0.22),
                            );
                            if let Some(initial) = name.chars().find(|c| c.is_alphanumeric()) {
                                ui.painter().text(
                                    disc.center(),
                                    egui::Align2::CENTER_CENTER,
                                    initial.to_uppercase().to_string(),
                                    theme::semibold(11.5),
                                    accent,
                                );
                            }
                        }
                        widgets::truncated(
                            ui,
                            RichText::new(name).font(theme::semibold(13.0)).strong(),
                        );
                    });
                    row.col(|ui| {
                        ui.label(
                            RichText::new(
                                lang.artist_summary(artist.albums.len(), artist.track_count),
                            )
                            .color(dim),
                        );
                    });
                    if row.response().clicked() {
                        actions.push(Action::Go(Nav::Artist(artist.name.clone())));
                    }
                    // (As for genres: the menu of the artist it was opened on.)
                    let menu_of = egui::Id::unique("oneum-artist-menu-key");
                    let response = row.response();
                    if response.secondary_clicked() {
                        response
                            .ctx
                            .data_mut(|d| d.insert_temp(menu_of, artist.name.clone()));
                    }
                    response.context_menu(|ui| {
                        if ui.ctx().data(|d| d.get_temp::<String>(menu_of)).as_deref()
                            != Some(artist.name.as_str())
                        {
                            ui.close();
                            return;
                        }
                        super::pin_menu_item(
                            ui,
                            s,
                            pinned,
                            crate::app::settings::Pin::Artist(artist.name.clone()),
                            actions,
                        );
                    });
                });
            });
        self.views.insert(nav.clone(), state);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Follow, Rediscover, RowKey, cursor_after, find_as_typed, folder_entries, follow_selection,
        index_without, is_another_list, name_entries, rediscover,
    };
    use crate::model::{Track, TrackId, test_track};
    use crate::ui::{NameKind, NameLists, Nav, Row};
    use std::collections::HashSet;
    use std::sync::Arc;

    const DAY: i64 = 86_400;
    const NOW: i64 = 2_000_000_000;

    /// The titles of the albums an artist's page shows for `query`, of a library
    /// holding `tracks` (`build_rows` asks the library itself for playlists and plays
    /// only: one with nothing in it will do).
    fn albums_on_the_page_of(artist: &str, query: &str, tracks: Vec<Track>) -> Vec<String> {
        use crate::library::LibrarySnapshot;
        let dir = tempfile::tempdir().expect("temp dir");
        let library = library_in(&dir);
        let snap = LibrarySnapshot::from_tracks(tracks);
        let rows = super::build_rows(
            &snap,
            &library,
            &crate::ui::Nav::Artist(artist.into()),
            query,
            None,
            Rediscover::Added,
            super::Lists {
                smart: &[],
                names: &NameLists::default(),
            },
        );
        library.shutdown();
        rows.iter()
            .map(|row| {
                let album = &snap.albums()[row.idx as usize];
                assert_eq!(row.key, album.key);
                album.title.clone()
            })
            .collect()
    }

    fn library_in(dir: &tempfile::TempDir) -> std::sync::Arc<crate::library::Library> {
        let (library, _) = crate::library::Library::open(crate::library::LibraryPaths {
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        })
        .expect("a library");
        library
    }

    /// Letters that find a song choose its row as a click does (the info panel then
    /// shows that song, not the one it was asked for before). Letters that find none
    /// choose nothing, and neither does Backspace once no letter is left.
    #[test]
    fn letters_choose_the_song_they_find() {
        let titles = ["Dynamite", "Eight"];
        let mut state = crate::ui::ListState {
            rows: (0..2u32)
                .map(|idx| Row {
                    key: u64::from(idx) + 10,
                    idx,
                })
                .collect(),
            ..Default::default()
        };
        let now = std::time::Instant::now();
        let title_of = |row: &Row| titles[row.idx as usize];
        assert!(find_as_typed(&mut state, "e", 0, now, title_of).found);
        assert_eq!(state.selection, HashSet::from([11]));
        assert!(!find_as_typed(&mut state, "x", 0, now, title_of).found);
        assert_eq!(state.selection, HashSet::from([11]), "as it was");
        assert!(!find_as_typed(&mut state, "", 0, now, title_of).found);
        assert!(!find_as_typed(&mut state, "", 2, now, title_of).found);
    }

    /// Rows dropped in their own list go before the row they were dropped at, counted
    /// without those that are moved themselves.
    #[test]
    fn rows_that_are_dropped_go_where_they_were_dropped() {
        let rows = [10, 11, 12, 13, 14];
        let to = |target: usize, moved: &[u64]| index_without(&rows, target, |r| moved.contains(r));
        assert_eq!(to(0, &[13]), 0, "to the top");
        assert_eq!(
            to(3, &[10]),
            2,
            "further down: the place it left does not count"
        );
        assert_eq!(to(1, &[13]), 1, "further up");
        assert_eq!(to(5, &[10, 12]), 3, "to the end");
        assert_eq!(to(3, &[11, 12, 13]), 1, "within themselves: as it was");
        assert_eq!(to(9, &[10]), 4, "past the end is the end");
        // Each row before the place is asked about once.
        let asked = std::cell::Cell::new(0);
        index_without(&rows, 4, |_| {
            asked.set(asked.get() + 1);
            true
        });
        assert_eq!(asked.get(), 4);
    }

    /// Another of the lists of Listen Again is another list, as another search and
    /// another order are: it is shown from its top. The same list with other songs in it
    /// (the library changed) stays where it was scrolled to.
    #[test]
    fn what_is_another_list_and_what_only_changed() {
        use crate::library::SortKey;
        let added = Some(Rediscover::Added);
        let built = (7, 3, "iu".to_string(), Some((SortKey::Title, true)), added);
        let sort = Some((SortKey::Title, true));
        assert!(!is_another_list(&built, "iu", sort, added));
        assert!(is_another_list(&built, "i", sort, added));
        assert!(is_another_list(&built, "iu", None, added));
        assert!(is_another_list(
            &built,
            "iu",
            Some((SortKey::Title, false)),
            added
        ));
        assert!(is_another_list(
            &built,
            "iu",
            sort,
            Some(Rediscover::MostPlayed)
        ));
    }

    /// Three songs of one artist spelled two ways, on two albums, and one of another.
    fn two_spellings() -> Vec<Track> {
        [
            (1, "Palette", "IU", "Palette"),
            (2, "Dlwlrma", "IU", "Palette"),
            (3, "Coin", "iu", "LILAC"),
            (4, "Come Together", "The Beatles", "Abbey Road"),
        ]
        .into_iter()
        .map(|(id, title, artist, album)| Track {
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            album_key: album.len() as u64,
            path: format!("/music/{album}/{id:03}.flac").into(),
            ..test_track(id)
        })
        .collect()
    }

    /// The artist view shows one artist for "IU" and "iu". Whichever of the two
    /// spellings a song, an album or the statistics hand on, the page it leads to is
    /// that artist's, with all the albums.
    #[test]
    fn an_artists_page_is_found_by_any_spelling_of_the_name() {
        for spelling in ["IU", "iu", "Iu"] {
            let mut albums = albums_on_the_page_of(spelling, "", two_spellings());
            albums.sort();
            assert_eq!(albums, ["LILAC", "Palette"], "{spelling:?}");
        }
        assert_eq!(
            albums_on_the_page_of("the beatles", "", two_spellings()),
            ["Abbey Road"]
        );
        // A name the library does not have leads nowhere.
        assert!(albums_on_the_page_of("IU 2", "", two_spellings()).is_empty());
    }

    /// What is typed into the search field of an artist's page narrows the albums to
    /// those with a song it finds, as it does in the list of all albums.
    #[test]
    fn a_search_on_an_artists_page_narrows_its_albums() {
        assert_eq!(
            albums_on_the_page_of("iu", "coin", two_spellings()),
            ["LILAC"]
        );
        assert_eq!(
            albums_on_the_page_of("iu", "dlwl", two_spellings()),
            ["Palette"]
        );
        assert!(albums_on_the_page_of("iu", "zzzz", two_spellings()).is_empty());
        // Only this artist's albums, whatever else the search would find.
        assert!(albums_on_the_page_of("iu", "abbey", two_spellings()).is_empty());
    }

    fn library() -> Vec<Arc<Track>> {
        // (id, added days ago, plays, last played days ago)
        [
            (1, 400, 12, Some(200)),
            (2, 400, 3, Some(2)),
            (3, 10, 0, None),
            (4, 1, 1, Some(45)),
            (5, 1, 30, Some(0)),
            (6, 90, 5, Some(31)),
        ]
        .into_iter()
        .map(|(id, added, plays, last)| {
            Arc::new(Track {
                added_at: NOW - added * DAY,
                play_count: plays,
                last_played_at: last.map(|days: i64| NOW - days * DAY),
                ..test_track(id)
            })
        })
        .collect()
    }

    fn ids(tracks: &[Arc<Track>], mode: Rediscover) -> Vec<i64> {
        rediscover(tracks, mode, NOW)
            .into_iter()
            .map(|i| tracks[i as usize].id)
            .collect()
    }

    #[test]
    fn the_listen_again_lists() {
        let tracks = library();
        // Newest first; added together: in the order they were found.
        assert_eq!(ids(&tracks, Rediscover::Added), [4, 5, 3, 6, 1, 2]);
        // Most plays first; never played songs are not in it.
        assert_eq!(ids(&tracks, Rediscover::MostPlayed), [5, 1, 6, 2, 4]);
        // Played before, but not for 30 days: longest ago first.
        assert_eq!(ids(&tracks, Rediscover::Forgotten), [1, 4, 6]);
        // "Recently played" comes from the play history, not from here.
        assert!(ids(&tracks, Rediscover::Played).is_empty());
        assert!(ids(&[], Rediscover::Added).is_empty());
    }

    #[test]
    fn the_genres_of_a_library() {
        let with = |id, genre: &str| {
            Arc::new(Track {
                genre: genre.into(),
                ..test_track(id)
            })
        };
        let tracks = vec![
            with(1, "Rock"),
            with(2, "rock; Indie"),
            with(3, "Jazz / jazz"),
            with(4, ""),
            with(5, "가요"),
            with(6, "ROCK"),
        ];
        let list = name_entries(&tracks, NameKind::Genre);
        let shown: Vec<(&str, usize)> = list.iter().map(|g| (g.name.as_str(), g.songs)).collect();
        // By name; spellings that differ in case are one genre, as first written; a song
        // that names a genre twice counts once; songs without a genre are not listed.
        assert_eq!(shown, [("Indie", 1), ("Jazz", 1), ("Rock", 3), ("가요", 1)]);
        assert!(name_entries(&[], NameKind::Genre).is_empty());
    }

    /// A song by `artist` on the album `album`, written by `composers`.
    fn written_by(id: TrackId, artist: &str, album: &str, composers: &[&str]) -> Track {
        Track {
            title: format!("Song {id}"),
            artist: artist.into(),
            album: album.into(),
            album_artist: artist.into(),
            album_key: crate::library::fnv1a64(format!("{artist}/{album}").as_bytes()),
            credits: crate::model::Credits {
                composers: composers.iter().map(|name| (*name).into()).collect(),
                ..Default::default()
            }
            .kept(),
            ..test_track(id)
        }
    }

    #[test]
    fn the_composers_of_a_library_and_the_songs_of_one() {
        let snap = crate::library::LibrarySnapshot::from_tracks(vec![
            written_by(1, "Orchestra", "One", &["Dvořák", "Johannes Brahms"]),
            // Another case and another Unicode form of the same name.
            written_by(2, "Quartet", "Two", &["DVOR\u{30c}A\u{301}K"]),
            written_by(
                3,
                "Pianist",
                "Three",
                &["Johannes Brahms", "Johannes Brahms"],
            ),
            written_by(4, "Singer", "Four", &[]),
        ]);
        let mut names = NameLists::default();
        // Only a view of names makes a list, and only its own.
        names.make_for(&Nav::Songs, &snap.tracks, 7);
        assert!(names.of(NameKind::Composer).is_empty());
        names.make_for(&Nav::Composers, &snap.tracks, 7);
        assert!(names.of(NameKind::Genre).is_empty());
        let shown: Vec<(&str, usize)> = names
            .of(NameKind::Composer)
            .iter()
            .map(|entry| (entry.name.as_str(), entry.songs))
            .collect();
        assert_eq!(shown, [("Dvořák", 2), ("Johannes Brahms", 2)]);
        // It is made again when the library has changed, and not before.
        names.make_for(&Nav::Composers, &[], 7);
        assert_eq!(names.of(NameKind::Composer).len(), 2);
        names.make_for(&Nav::Composers, &[], 8);
        assert!(names.of(NameKind::Composer).is_empty());
        names.make_for(&Nav::Composers, &snap.tracks, 9);

        let temp = tempfile::tempdir().expect("temp dir");
        let library = library_in(&temp);
        let rows = |nav: &Nav, query: &str| -> Vec<u32> {
            super::build_rows(
                &snap,
                &library,
                nav,
                query,
                None,
                Rediscover::default(),
                super::Lists {
                    smart: &[],
                    names: &names,
                },
            )
            .iter()
            .map(|row| row.idx)
            .collect()
        };
        let songs = |name: &str| -> Vec<TrackId> {
            let mut ids: Vec<TrackId> = rows(&Nav::Composer(name.into()), "")
                .iter()
                .map(|&i| snap.tracks[i as usize].id)
                .collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(rows(&Nav::Composers, ""), [0, 1]);
        assert_eq!(rows(&Nav::Composers, "brahms"), [1]);
        assert_eq!(songs("dvořák"), [1, 2]);
        assert_eq!(songs("Johannes Brahms"), [1, 3]);
        assert!(songs("Mozart").is_empty());
        library.shutdown();
    }

    #[test]
    fn an_artists_page_has_the_albums_of_others_after_its_own() {
        let mut guest = written_by(3, "Host", "Theirs", &[]);
        guest.artist = "Host feat. Guest".into();
        let snap = crate::library::LibrarySnapshot::from_tracks(vec![
            written_by(1, "Guest", "Zeta", &[]),
            written_by(2, "Host", "Alpha", &[]),
            guest,
        ]);
        let artist = snap.artist_named("guest").expect("the guest has a page");
        assert_eq!(artist.albums.len(), 1);
        assert_eq!(artist.appears_on.len(), 1);
        let temp = tempfile::tempdir().expect("temp dir");
        let library = library_in(&temp);
        let titles: Vec<&str> = super::build_rows(
            &snap,
            &library,
            &Nav::Artist("Guest".into()),
            "",
            None,
            Rediscover::default(),
            super::Lists {
                smart: &[],
                names: &NameLists::default(),
            },
        )
        .iter()
        .map(|row| snap.albums()[row.idx as usize].title.as_str())
        .collect();
        library.shutdown();
        assert_eq!(titles, ["Zeta", "Theirs"]);
        // What the artist's menus play is the artist's own songs.
        let own: Vec<TrackId> = snap
            .artist_tracks(artist)
            .iter()
            .map(|&i| snap.tracks[i as usize].id)
            .collect();
        assert_eq!(own, [1]);
        for lang in [crate::i18n::Lang::Ko, crate::i18n::Lang::En] {
            let own = lang.artist_summary(1, 1);
            let said = lang.artist_page_summary(artist);
            assert!(said.starts_with(&own) && said.len() > own.len(), "{said}");
        }
    }

    #[test]
    fn the_genres_of_a_tag() {
        let of = |tag: &'static str| super::genres(tag).collect::<Vec<_>>();
        assert_eq!(
            of("Rock; Indie / Alternative"),
            ["Rock", "Indie", "Alternative"]
        );
        assert_eq!(of("K-Pop"), ["K-Pop"]);
        assert_eq!(of(" Jazz ,, Fusion| "), ["Jazz", "Fusion"]);
        assert!(of("").is_empty() && of(" ; / ").is_empty());
    }

    #[test]
    fn a_list_is_never_longer_than_its_limit() {
        let many: Vec<Arc<Track>> = (1..=1000).map(|id| Arc::new(test_track(id))).collect();
        assert_eq!(
            rediscover(&many, Rediscover::Added, NOW).len(),
            super::REDISCOVER_LIMIT
        );
    }

    #[test]
    fn the_folders_inside_a_folder() {
        use std::path::{Path, PathBuf};
        let track = |path: &str| {
            let mut t = test_track(1);
            t.path = PathBuf::from(path);
            std::sync::Arc::new(t)
        };
        let tracks = vec![
            track("/m/Beatles/Abbey Road/1.flac"),
            track("/m/Beatles/Abbey Road/2.flac"),
            track("/m/Beatles/loose.flac"),
            track("/m/아이유/Palette/1.flac"),
            track("/m/top.flac"),
            track("/elsewhere/a.flac"),
            // The tracks of a CUE sheet are in the sheet's folder.
            track("/m/Live/concert.cue/01"),
            track("/m/Live/concert.cue/02"),
        ];
        let names = |folder: &str| -> Vec<(String, usize)> {
            folder_entries(&tracks, Path::new(folder), &[])
                .into_iter()
                .map(|e| (e.name, e.songs))
                .collect()
        };
        assert_eq!(
            names("/m"),
            [
                ("Beatles".into(), 3),
                ("Live".into(), 2),
                ("아이유".into(), 1)
            ]
        );
        assert!(names("/m/Live").is_empty());
        assert_eq!(names("/m/Beatles"), [("Abbey Road".into(), 2)]);
        assert!(names("/m/Beatles/Abbey Road").is_empty());
        // The top: the music folders, with every song under them.
        let top = folder_entries(&tracks, Path::new(""), &[PathBuf::from("/m")]);
        assert_eq!(top.len(), 1);
        assert_eq!((top[0].name.as_str(), top[0].songs), ("m", 7));
    }
    /// The keyboard's cursor stays in place when its row goes: the row that follows
    /// takes it, the last row when there is none.
    #[test]
    fn the_cursor_stays_where_its_row_was() {
        struct Key(u64);
        impl RowKey for Key {
            fn key(&self) -> u64 {
                self.0
            }
        }
        let rows = |keys: &[u64]| keys.iter().map(|k| Key(*k)).collect::<Vec<_>>();
        let before = rows(&[10, 20, 30, 40]);
        // Still there: nothing changes, wherever it is now.
        assert_eq!(
            cursor_after(&before, &rows(&[40, 30, 20]), Some(20)),
            Some(20)
        );
        // Gone from the middle: the row that came up takes it.
        assert_eq!(
            cursor_after(&before, &rows(&[10, 30, 40]), Some(20)),
            Some(30)
        );
        // Gone from the end, and several at once: the last row.
        assert_eq!(
            cursor_after(&before, &rows(&[10, 20, 30]), Some(40)),
            Some(30)
        );
        assert_eq!(cursor_after(&before, &rows(&[10]), Some(30)), Some(10));
        // Nothing left, nothing to be at; no cursor, none made up.
        assert_eq!(cursor_after(&before, &rows(&[]), Some(20)), None);
        assert_eq!(cursor_after(&before, &rows(&[10, 30]), None), None);
        // A cursor that was in no row of the list before (another list's).
        assert_eq!(cursor_after(&before, &rows(&[10, 30]), Some(99)), None);
    }

    /// Letters typed into a list find a song, and Backspace takes the last of them
    /// back: right after letters it is their key, not "remove from the playlist"
    /// (which took the song that had just been found out of the playlist).
    #[test]
    fn backspace_takes_back_a_letter_typed_to_find_a_song() {
        use crate::ui::ListState;
        use std::time::{Duration, Instant};
        let titles = ["Come Together", "Something", "Sun King", "Because"];
        let rows: Vec<Row> = (0..titles.len())
            .map(|i| Row {
                key: 10 + i as u64,
                idx: i as u32,
            })
            .collect();
        let mut state = ListState {
            rows,
            ..Default::default()
        };
        let title_of = |row: &Row| titles[row.idx as usize];
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let selected = |state: &ListState| state.selection.iter().copied().collect::<Vec<_>>();
        // Backspace with no letters typed is not theirs: it is "remove".
        let made = find_as_typed(&mut state, "", 1, at(0), title_of);
        assert_eq!((made.took_backspace, made.typing), (false, false));
        // "s", "o": Something. But "su" was meant.
        find_as_typed(&mut state, "s", 0, at(100), title_of);
        let made = find_as_typed(&mut state, "o", 0, at(300), title_of);
        assert_eq!((made.took_backspace, made.typing), (false, true));
        assert_eq!(
            (state.typeahead.as_str(), selected(&state)),
            ("so", vec![11])
        );
        let made = find_as_typed(&mut state, "", 1, at(500), title_of);
        assert_eq!((made.took_backspace, made.typing), (true, true));
        assert_eq!(
            (state.typeahead.as_str(), selected(&state)),
            ("s", vec![11])
        );
        find_as_typed(&mut state, "u", 0, at(700), title_of);
        assert_eq!(
            (state.typeahead.as_str(), selected(&state)),
            ("su", vec![12])
        );
        // Held down, Backspace takes all letters back (what the letters that are left
        // find is selected: "s" again), and goes on being theirs when none is left:
        // the song stays selected, and stays in the list.
        for (n, ms) in [900, 950, 1000, 1050, 1900].into_iter().enumerate() {
            let made = find_as_typed(&mut state, "", 1, at(ms), title_of);
            assert!(made.took_backspace, "Backspace number {n}");
        }
        assert_eq!((state.typeahead.as_str(), selected(&state)), ("", vec![11]));
        // Letters typed after that begin anew.
        find_as_typed(&mut state, "b", 0, at(2000), title_of);
        assert_eq!(
            (state.typeahead.as_str(), selected(&state)),
            ("b", vec![13])
        );
        // A while after the last letter, they are forgotten, and Backspace is "remove"
        // again.
        let made = find_as_typed(&mut state, "", 1, at(3500), title_of);
        assert_eq!((made.took_backspace, made.typing), (false, false));
        assert_eq!((state.typeahead.as_str(), selected(&state)), ("", vec![13]));
    }

    /// A row names its song by its place in the library it was built from. When the
    /// library has changed since (a scan found a song that comes before), the place is
    /// another song's: rows older than the library are not read for their songs. (A
    /// command of the menus that came before the list was drawn again once acted on
    /// the neighbour of the selected song, and Song Info showed it.)
    #[test]
    fn rows_older_than_the_library_are_not_read_for_their_songs() {
        use crate::library::LibrarySnapshot;
        use crate::ui::ListState;
        let song = |id: TrackId, title: &str| Track {
            title: title.into(),
            ..test_track(id)
        };
        let (a, b, c): (TrackId, TrackId, TrackId) = (1, 2, 3);
        // The list of all songs, built while the library held B and C; C is selected.
        let before = LibrarySnapshot::from_tracks(vec![song(b, "B"), song(c, "C")]);
        let rows: Vec<Row> = [b, c]
            .into_iter()
            .map(|id| Row {
                key: id as u64,
                idx: before.index_of(id).unwrap(),
            })
            .collect();
        let state = ListState {
            rows,
            rows_generation: Some(7),
            selection: HashSet::from([c as u64]),
            anchor: Some(c as u64),
            cursor: Some(c as u64),
            ..Default::default()
        };
        assert_eq!(
            super::songs_of_selection(&before, 7, &state),
            (vec![c], Some(c))
        );
        assert_eq!(super::song_of_anchor(&before, 7, &state), Some(c));
        // A scan brings A, which comes before both: every place is one further on.
        let now = LibrarySnapshot::from_tracks(vec![song(a, "A"), song(b, "B"), song(c, "C")]);
        assert_eq!(now.index_of(b), before.index_of(c), "B is where C was");
        // The rows are of the library as it was: nothing is read from them (not B).
        assert_eq!(super::songs_of_selection(&now, 8, &state), (vec![], None));
        assert_eq!(super::song_of_anchor(&now, 8, &state), None);
        assert!(state.rows_as_of(8).is_none() && state.rows_as_of(7).is_some());
        // Rows that were never built are of no library.
        assert!(ListState::default().rows_as_of(0).is_none());
    }

    /// The selection follows the music when it was the song that played, alone: to
    /// the row of the song that plays now, or nowhere when the list does not have it.
    #[test]
    fn the_selection_of_the_song_that_played_follows_the_music() {
        // A playlist: row keys are its items, and song 2 is in it twice.
        let songs: [TrackId; 5] = [1, 2, 3, 2, 4];
        let rows: Vec<Row> = (0..songs.len())
            .map(|i| Row {
                key: 100 + i as u64,
                idx: i as u32,
            })
            .collect();
        let track_of = |row: &Row| songs.get(row.idx as usize).copied();
        let follow = |selected: &[u64], from: TrackId, to: TrackId, step: isize| {
            let selection: HashSet<u64> = selected.iter().copied().collect();
            follow_selection(&rows, &selection, track_of, from, to, step)
        };
        // The song that played was selected: the selection goes to the one after it.
        assert_eq!(follow(&[100], 1, 2, 1), Follow::To(101));
        assert_eq!(follow(&[102], 3, 4, 1), Follow::To(104));
        // Back to the one before (Previous).
        assert_eq!(follow(&[102], 3, 1, -2), Follow::To(100));
        // A song that is in the list twice: the copy the queue went to. On to the next
        // one, or back with Previous: the neighbour either way (Previous from the last
        // row once went to the first copy).
        assert_eq!(follow(&[102], 3, 2, 1), Follow::To(103));
        assert_eq!(follow(&[102], 3, 2, -1), Follow::To(101));
        assert_eq!(follow(&[104], 4, 2, -1), Follow::To(103));
        // A jump to the first copy (a tap on it in the queue), and a queue that starts
        // over at its first song (repeat all): the copy that far away.
        assert_eq!(follow(&[104], 4, 2, -3), Follow::To(101));
        assert_eq!(follow(&[104], 4, 1, -4), Follow::To(100));
        // Not known how far (0), or in another order: the nearest copy, the lower one
        // of two as near.
        assert_eq!(follow(&[102], 3, 2, 0), Follow::To(103));
        assert_eq!(follow(&[100], 1, 2, 7), Follow::To(103));
        // The song that plays now is not in the list: nothing is selected any more.
        assert_eq!(follow(&[100], 1, 9, 1), Follow::LetGo);
        // Another song than the one that played is selected: it stays.
        assert_eq!(follow(&[102], 1, 2, 1), Follow::Stay);
        // Several songs, among them the one that played: they stay.
        assert_eq!(follow(&[100, 102], 1, 2, 1), Follow::Stay);
        // Nothing selected (the info shows what plays anyway), a selection that is in
        // no row, the same song again: nothing to do.
        assert_eq!(follow(&[], 1, 2, 1), Follow::Stay);
        assert_eq!(follow(&[999], 1, 2, 1), Follow::Stay);
        assert_eq!(follow(&[100], 1, 1, 0), Follow::Stay);
        // The same song again, another copy of it (a playlist that holds it twice in a
        // row, or once more further on): the copy the queue went to. Without another
        // copy the row stays.
        let twice: [TrackId; 4] = [7, 7, 8, 7];
        let rows: Vec<Row> = (0..twice.len())
            .map(|i| Row {
                key: 200 + i as u64,
                idx: i as u32,
            })
            .collect();
        let track_of = |row: &Row| twice.get(row.idx as usize).copied();
        let follow = |selected: u64, from: TrackId, to: TrackId, step: isize| {
            follow_selection(&rows, &HashSet::from([selected]), track_of, from, to, step)
        };
        assert_eq!(follow(200, 7, 7, 1), Follow::To(201));
        assert_eq!(follow(201, 7, 7, 2), Follow::To(203));
        assert_eq!(follow(202, 8, 8, 1), Follow::Stay);
    }
}
