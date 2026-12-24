//! Changing what a list shows and holds, on a phone: the order of its songs, several
//! songs at once, and a row carried to another place with a finger.
//!
//! What a desk does with column headers, ⌘-clicks and dragging rows.
use super::super::icons::{self, Icon};
use super::super::{Action, ListState, Nav, OneumApp, Row, theme};
use super::{Phone, Reorder, ReorderList, SIDE, Sheet, font, held, pill_button};
use crate::i18n::Strings;
use crate::library::SortKey;
use crate::model::TrackId;
use crate::playback::Command;
use eframe::egui::{self, Align, Align2, Layout, Rect, RichText, Sense, Ui, pos2, vec2};
use std::collections::HashSet;

/// The orders a list of songs can be put in, with what each is called.
fn sort_choices(s: &Strings) -> [(SortKey, &'static str); 10] {
    [
        (SortKey::Title, s.col_title),
        (SortKey::Artist, s.col_artist),
        (SortKey::Album, s.col_album),
        (SortKey::Year, s.col_year),
        (SortKey::Duration, s.col_duration),
        (SortKey::PlayCount, s.info_plays),
        (SortKey::Rating, s.col_rating),
        (SortKey::DateAdded, s.phone_sort_added),
        (SortKey::LastPlayed, s.col_last_played),
        (SortKey::Format, s.col_format),
    ]
}

/// The direction an order starts in when it is chosen: what one looks for first is at
/// the top (the songs played most, the ones added last), names from their beginning.
fn starts_ascending(key: SortKey) -> bool {
    !matches!(
        key,
        SortKey::PlayCount | SortKey::DateAdded | SortKey::LastPlayed | SortKey::Rating
    )
}

/// Whether the listener chooses the order of this list's songs. Not where the order is
/// the list's own (an album, a playlist, the "listen again" lists), as on a desk.
pub(super) fn sortable(nav: &Nav) -> bool {
    matches!(
        nav,
        Nav::Songs
            | Nav::Favorites
            | Nav::Genre(_)
            | Nav::Composer(_)
            | Nav::Smart(_)
            | Nav::Folder(_)
    )
}

/// Whether the list of this view has a search field of its own (the search tab looks
/// through the whole library; this narrows what one view shows).
pub(super) fn searchable(nav: &Nav) -> bool {
    !matches!(nav, Nav::Stats | Nav::Recent | Nav::Network)
}

/// Whether several songs of this list can be chosen at once.
pub(super) fn selectable(nav: &Nav) -> bool {
    matches!(
        nav,
        Nav::Songs
            | Nav::Favorites
            | Nav::Genre(_)
            | Nav::Composer(_)
            | Nav::Smart(_)
            | Nav::Folder(_)
            | Nav::Album(_)
            | Nav::Playlist(_)
            | Nav::Recent
    )
}

/// Where a row that was at `from` and is let go of in the gap `to` (0 is before the
/// first row) ends up in the list with it taken out. `None` if that is where it is.
pub(super) fn drop_place(from: usize, to: usize) -> Option<(usize, usize)> {
    if to == from || to == from + 1 {
        return None;
    }
    Some((from, if to > from { to - 1 } else { to }))
}

/// A word to tap, with room for a finger around it. True when it was tapped.
pub(super) fn word_button(ui: &mut Ui, label: &str, color: egui::Color32) -> bool {
    let text = RichText::new(label)
        .font(theme::semibold(14.5))
        .color(color);
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    let size = vec2(galley.size().x + 16.0, 36.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let color = if held(ui, &response) {
        color.gamma_multiply(0.6)
    } else {
        color
    };
    ui.painter().galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
    response.clicked()
}

/// What marks a line of a sheet as the choice that is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Chosen,
    Ascending,
    Descending,
}

/// A line of a sheet that is one of several choices: what it is called and, at its
/// right, the mark of the one that is on. True when it was tapped.
fn choice_item(ui: &mut Ui, label: &str, mark: Option<Mark>) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 50.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, true, mark.is_some(), label)
    });
    if held(ui, &response) {
        ui.painter()
            .rect_filled(rect, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    let accent = theme::accent(ui.visuals().dark_mode);
    let color = if mark.is_some() {
        accent
    } else {
        ui.visuals().strong_text_color()
    };
    ui.painter().text(
        pos2(rect.left() + SIDE + 6.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font(17.0),
        color,
    );
    let at = pos2(rect.right() - SIDE - 14.0, rect.center().y);
    match mark {
        Some(Mark::Chosen) => icons::paint(
            ui.painter(),
            Rect::from_center_size(at, egui::Vec2::splat(20.0)),
            Icon::Check,
            accent,
        ),
        Some(direction) => {
            let arrow = if direction == Mark::Ascending {
                "▲"
            } else {
                "▼"
            };
            ui.painter()
                .text(at, Align2::CENTER_CENTER, arrow, font(14.0), accent);
        }
        None => {}
    }
    response.clicked()
}

/// Whether every row that is shown is chosen. (Rows a search does not show may be
/// chosen too: as many as are shown are not all of these.)
fn all_chosen(selection: &HashSet<u64>, rows: &[Row]) -> bool {
    !rows.is_empty()
        && selection.len() >= rows.len()
        && rows.iter().all(|row| selection.contains(&row.key))
}

/// Chooses all rows that are shown, or none of them. What is chosen beside them, out
/// of sight while the list is searched, stays as it is.
fn choose_all(selection: &mut HashSet<u64>, rows: &[Row], choose: bool) {
    for row in rows {
        if choose {
            selection.insert(row.key);
        } else {
            selection.remove(&row.key);
        }
    }
}

/// The chosen rows of a list in the order it has, those among them that a search does
/// not show just now.
fn chosen_rows(state: &ListState) -> impl Iterator<Item = &Row> {
    state
        .unsearched
        .as_ref()
        .unwrap_or(&state.rows)
        .iter()
        .filter(|row| state.selection.contains(&row.key))
}

impl OneumApp {
    /// Leaves the choosing of several songs, with nothing chosen.
    pub(super) fn phone_end_selection(&mut self) {
        if let Some(nav) = self.phone.selecting.take()
            && let Some(state) = self.views.get_mut(&nav)
        {
            state.selection.clear();
        }
    }

    /// The search field of the list of `nav`, between the page's bar and the list. It
    /// is there while it was asked for or holds a search: what a list shows is never
    /// narrowed without the field that says by what.
    pub(super) fn phone_list_search(&mut self, ui: &mut Ui, nav: &Nav) {
        let s = self.s();
        let asked_for = self.phone.searching.as_ref() == Some(nav);
        let holds = self
            .views
            .get(nav)
            .is_some_and(|state| !state.query.is_empty());
        if !asked_for && !holds {
            return;
        }
        let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
        let field = outer.shrink2(vec2(SIDE, 2.0));
        ui.painter()
            .rect_filled(field, 12.0, ui.visuals().faint_bg_color);
        let mut field_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("phone-list-search")
                .max_rect(field.shrink2(vec2(10.0, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        let mut put_away = false;
        {
            let ui = &mut field_ui;
            let (icon, _) = ui.allocate_exact_size(egui::Vec2::splat(18.0), Sense::hover());
            icons::paint(
                ui.painter(),
                icon,
                Icon::Search,
                ui.visuals().weak_text_color(),
            );
            let room = ui.available_width() - 40.0;
            let state = self.views.entry(nav.clone()).or_default();
            let edit = egui::TextEdit::singleline(&mut state.query)
                .hint_text(s.phone_search_here_hint)
                .font(font(17.0))
                .frame(egui::Frame::NONE)
                .align(Align2::LEFT_CENTER)
                .desired_width(room);
            let response = ui.add(edit);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, s.phone_search_here)
            });
            if std::mem::take(&mut self.phone.focus_list_search) {
                response.request_focus();
            }
            if super::super::widgets::icon_button(ui, Icon::Close, s.clear_search, 32.0, false)
                .clicked()
            {
                put_away = true;
            }
        }
        ui.add_space(4.0);
        if put_away {
            self.phone.searching = None;
            if let Some(state) = self.views.get_mut(nav) {
                state.query.clear();
            }
        }
    }

    /// The sheet of what can be done with the entries chosen in the queue. True when
    /// it is done with.
    pub(super) fn phone_queue_selection_items(&mut self, ui: &mut Ui) -> bool {
        let s = self.s();
        // In the order they play, with the songs they are.
        let chosen: Vec<(u64, TrackId)> = self
            .player
            .queue
            .iter()
            .filter(|item| self.queue_selection.contains(&item.id))
            .map(|item| (item.id, item.track))
            .collect();
        if chosen.is_empty() {
            return true;
        }
        Self::sheet_heading(ui, &self.lang.selected_count(chosen.len()), "");
        let ids: Vec<u64> = chosen.iter().map(|(id, _)| *id).collect();
        let done = |app: &mut Self| {
            app.queue_selection.clear();
            app.phone.queue_selecting = false;
        };
        if Self::sheet_item(ui, Icon::Play, s.move_to_top, false) {
            self.core
                .player
                .send(Command::MoveItems { ids, to_index: 0 });
            done(self);
            return true;
        }
        if Self::sheet_item(ui, Icon::Playlist, s.add_to_playlist, false) {
            let tracks = chosen.iter().map(|(_, track)| *track).collect();
            self.phone.sheet = Some(Sheet::AddToPlaylist(tracks));
            done(self);
            return false;
        }
        if Self::sheet_item(ui, Icon::Trash, s.remove_from_queue, true) {
            self.core.player.send(Command::RemoveItems(ids));
            done(self);
            return true;
        }
        false
    }

    /// The line above a list's songs: how many there are and how long they play, and at
    /// its right the ways to put them in another order and to choose several of them.
    pub(super) fn phone_list_tools(&mut self, ui: &mut Ui, nav: &Nav, rows: &[Row]) {
        let s = self.s();
        let selecting = self.phone.selecting.as_ref() == Some(nav);
        let accent = theme::accent(ui.visuals().dark_mode);
        let (chosen, total) = self
            .views
            .get(nav)
            .map_or((0, 0), |state| (state.selection.len(), state.total_ms));
        let text = if selecting {
            self.lang.selected_count(chosen)
        } else {
            // Added up when the rows were made, not in every frame.
            format!(
                "{} · {}",
                self.lang.song_count(rows.len()),
                self.lang.total_time(total)
            )
        };
        let mut begin = false;
        let mut end = false;
        let mut sort = false;
        ui.horizontal(|ui| {
            ui.add_space(SIDE);
            ui.label(RichText::new(text).font(font(13.0)).color(theme::dim(ui)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(SIDE - 6.0);
                ui.spacing_mut().item_spacing.x = 6.0;
                let button = |ui: &mut Ui, label: &str| word_button(ui, label, accent);
                if selecting {
                    end = button(ui, s.phone_done);
                } else {
                    if selectable(nav) {
                        begin = button(ui, s.phone_select);
                    }
                    if sortable(nav) {
                        sort = button(ui, s.phone_sort);
                    }
                }
            });
        });
        if begin {
            self.phone_end_selection();
            // Songs chosen in an earlier round that was left another way (a swipe
            // back, another tab) are not chosen in this one: "Remove" would take them
            // too, out of sight.
            if let Some(state) = self.views.get_mut(nav) {
                state.selection.clear();
            }
            self.phone.selecting = Some(nav.clone());
        }
        if end {
            self.phone_end_selection();
        }
        if sort {
            self.phone.sheet = Some(Sheet::Sort(nav.clone()));
        }
    }

    /// In the place of "Play" and "Shuffle" while songs are being chosen: what to do
    /// with the chosen ones, and all of them at once.
    pub(super) fn phone_selection_bar(&mut self, ui: &mut Ui, nav: &Nav, rows: &[Row]) {
        let s = self.s();
        let (chosen, all) = self.views.get(nav).map_or((0, false), |state| {
            (state.selection.len(), all_chosen(&state.selection, rows))
        });
        let mut act = false;
        let mut toggle = false;
        ui.horizontal(|ui| {
            ui.add_space(SIDE);
            let width = (ui.available_width() - SIDE - 10.0) / 2.0;
            ui.spacing_mut().item_spacing.x = 10.0;
            act = pill_button(ui, Icon::More, s.phone_selected_songs, width, true).clicked();
            let label = if all {
                s.phone_deselect
            } else {
                s.menu_select_all
            };
            toggle = pill_button(ui, Icon::Check, label, width, false).clicked();
        });
        if act {
            if chosen == 0 {
                self.info_toast(s.phone_nothing_selected);
            } else {
                self.phone.sheet = Some(Sheet::Selection(nav.clone()));
            }
        }
        if toggle {
            let state = self.views.entry(nav.clone()).or_default();
            choose_all(&mut state.selection, rows, !all);
        }
    }

    /// The songs chosen in the list of `nav`, in the order the list shows them, with
    /// the keys of their rows (in a playlist: its items).
    fn phone_chosen(&mut self, nav: &Nav) -> (Vec<TrackId>, Vec<u64>) {
        // (A row's song is found by its place in the library: the rows are made
        // current first. Under the raised player the page was not drawn in this
        // pass, and the library may have changed since it was.)
        self.ensure_rows(nav);
        let mut tracks = Vec::new();
        let mut keys = Vec::new();
        if let Some(state) = self.views.get(nav) {
            for row in chosen_rows(state) {
                if let Some(track) = self.snapshot.tracks.get(row.idx as usize) {
                    tracks.push(track.id);
                    keys.push(row.key);
                }
            }
        }
        (tracks, keys)
    }

    /// The sheet of what can be done with the chosen songs. True when it is done with.
    pub(super) fn phone_selection_items(
        &mut self,
        ui: &mut Ui,
        nav: &Nav,
        actions: &mut Vec<Action>,
    ) -> bool {
        let s = self.s();
        let (tracks, keys) = self.phone_chosen(nav);
        if tracks.is_empty() {
            return true;
        }
        Self::sheet_heading(ui, &self.lang.selected_count(tracks.len()), "");
        if Self::sheet_item(ui, Icon::Play, s.play_now, false) {
            actions.push(Action::PlayTracks(tracks, 0));
            self.phone_end_selection();
            return true;
        }
        if Self::sheet_item(ui, Icon::Play, s.play_next, false) {
            actions.push(Action::PlayNext(tracks));
            self.phone_end_selection();
            return true;
        }
        if Self::sheet_item(ui, Icon::Queue, s.add_to_queue, false) {
            self.info_toast(self.lang.added_to_queue(tracks.len()));
            actions.push(Action::Enqueue(tracks));
            self.phone_end_selection();
            return true;
        }
        if Self::sheet_item(ui, Icon::Playlist, s.add_to_playlist, false) {
            self.phone.sheet = Some(Sheet::AddToPlaylist(tracks));
            self.phone_end_selection();
            return false;
        }
        // All of them favourites already: the heart takes them out again.
        let all_favorite = tracks
            .iter()
            .all(|id| self.snapshot.get(*id).is_some_and(|track| track.favorite));
        let (icon, label) = if all_favorite {
            (Icon::HeartFilled, s.remove_favorite)
        } else {
            (Icon::Heart, s.add_favorite)
        };
        if Self::sheet_item(ui, icon, label, false) {
            actions.push(Action::SetFavorite(tracks, !all_favorite));
            self.phone_end_selection();
            return true;
        }
        if Self::sheet_item(ui, Icon::Tag, s.menu_correct, false) {
            actions.push(Action::CorrectSongs(tracks));
            self.phone_end_selection();
            return true;
        }
        match nav {
            Nav::Playlist(id) => {
                if Self::sheet_item(ui, Icon::Trash, s.remove_from_playlist, true) {
                    let items = keys.into_iter().map(|key| key as i64).collect();
                    actions.push(Action::RemoveFromPlaylist(*id, items));
                    self.phone_end_selection();
                    return true;
                }
            }
            _ => {
                if Self::sheet_item(ui, Icon::Trash, s.remove_from_library, true) {
                    actions.push(Action::RemoveFromLibrary(tracks));
                    self.phone_end_selection();
                    return true;
                }
            }
        }
        false
    }

    /// The sheet of the orders a list can be put in. True when one was chosen.
    pub(super) fn phone_sort_items(&mut self, ui: &mut Ui, nav: &Nav) -> bool {
        let s = self.s();
        Self::sheet_heading(ui, s.phone_sort, &self.phone_nav_title(nav));
        let current = self.views.get(nav).and_then(|state| state.sort);
        let mut chosen: Option<Option<(SortKey, bool)>> = None;
        if choice_item(
            ui,
            s.phone_sort_default,
            current.is_none().then_some(Mark::Chosen),
        ) {
            chosen = Some(None);
        }
        for (key, label) in sort_choices(s) {
            let mark = match current {
                Some((on, true)) if on == key => Some(Mark::Ascending),
                Some((on, false)) if on == key => Some(Mark::Descending),
                _ => None,
            };
            if choice_item(ui, label, mark) {
                // The order that is on turns around; another one starts where one
                // looks first.
                chosen = Some(Some(match current {
                    Some((on, ascending)) if on == key => (key, !ascending),
                    _ => (key, starts_ascending(key)),
                }));
            }
        }
        match chosen {
            Some(sort) => {
                self.views.entry(nav.clone()).or_default().sort = sort;
                true
            }
            None => false,
        }
    }
}

impl Phone {
    /// The row that is being carried, if one is and its list is still drawn. A row
    /// whose list was not drawn in the pass before this one (the player was put away
    /// under the finger, another page took the place of its page) is carried no more:
    /// let go of out of sight, it would be put down the next time its list shows, by a
    /// finger that is long gone.
    pub(super) fn carried(&mut self, ctx: &egui::Context) -> Option<Reorder> {
        let pass = ctx.cumulative_pass_nr();
        if self.reorder.is_some_and(|carried| carried.seen + 1 < pass) {
            self.reorder = None;
        }
        self.reorder
    }

    /// The handle at the right of a row by which it is carried to another place (what
    /// a screen reader calls it is `label`). Taking hold of it begins that;
    /// [`Self::follow_reorder`] goes on with it. `key` is the row itself (the entry of
    /// the queue, the item of the playlist), `index` where it stands in `list` now.
    pub(super) fn reorder_grip(
        &mut self,
        ui: &mut Ui,
        list: ReorderList,
        key: u64,
        index: usize,
        at: Rect,
        label: &str,
    ) {
        let response = ui.interact(at, ui.scope_id().with("grip"), Sense::drag());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        let color = if self.is_carried(list, key) {
            theme::accent(ui.visuals().dark_mode)
        } else {
            ui.visuals().weak_text_color()
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(at.center(), egui::Vec2::splat(20.0)),
            Icon::Grip,
            color,
        );
        if response.drag_started() && self.carried(ui.ctx()).is_none() {
            self.reorder = Some(Reorder {
                list,
                key,
                from: index,
                to: index,
                seen: ui.ctx().cumulative_pass_nr(),
            });
        }
    }

    /// Whether the row `key` of `list` is the one being carried.
    pub(super) fn is_carried(&self, list: ReorderList, key: u64) -> bool {
        self.reorder
            .is_some_and(|carried| carried.list == list && carried.key == key)
    }

    /// Goes on with a row of `list` that is being carried: marks the gap it would go
    /// to, moves the list along when the finger is near its upper or lower end, and
    /// when the finger lets go says which row it is and where it goes in the list with
    /// it taken out. `rows` is where the rows are (all of them, also those out of
    /// view), `height` that of one, `count` how many there are and `key_at` which row
    /// stands at a place now. `taken`: the system took the finger in this pass.
    ///
    /// The row is found by what it is, in the list as it is now: when the list changed
    /// under the finger, the row at the place the carried one had is another one. A
    /// row that is no longer in its list is carried no more.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn follow_reorder(
        &mut self,
        ui: &mut Ui,
        list: ReorderList,
        rows: Rect,
        height: f32,
        count: usize,
        taken: bool,
        key_at: impl Fn(usize) -> Option<u64>,
    ) -> Option<(u64, usize)> {
        let carried = self
            .carried(ui.ctx())
            .filter(|carried| carried.list == list)?;
        // (Nearly always where it stood: the list is gone through only when not.)
        let stands = |index: usize| key_at(index) == Some(carried.key);
        let from = if stands(carried.from) {
            Some(carried.from)
        } else {
            (0..count).find(|index| stands(*index))
        };
        let Some(from) = from else {
            self.reorder = None;
            return None;
        };
        let (at, down) = ui.input(|i| (i.pointer.latest_pos(), i.pointer.primary_down()));
        if !down {
            self.reorder = None;
            // A finger the system took (a call, the swipe to another app) put nothing
            // down: the row stays where it was.
            if taken {
                return None;
            }
            return drop_place(from, carried.to.min(count)).map(|(_, to)| (carried.key, to));
        }
        let to = at.map_or(carried.to.min(count), |at| {
            (((at.y - rows.top()) / height) + 0.5)
                .floor()
                .clamp(0.0, count as f32) as usize
        });
        self.reorder = Some(Reorder {
            from,
            to,
            seen: ui.ctx().cumulative_pass_nr(),
            ..carried
        });
        let at = at?;
        // Near an end of what is in view the list moves along, so that a row can be
        // carried further than the screen shows.
        const ZONE: f32 = 64.0;
        const STEP: f32 = 9.0;
        let view = ui.clip_rect();
        let step = if at.y < view.top() + ZONE {
            STEP
        } else if at.y > view.bottom() - ZONE {
            -STEP
        } else {
            0.0
        };
        if step != 0.0 {
            ui.scroll_with_delta_animation(vec2(0.0, step), egui::style::ScrollAnimation::none());
        }
        // (Before the first row the mark is kept inside what is drawn.)
        let y = (rows.top() + to as f32 * height).max(view.top() + 2.0);
        let accent = theme::accent(ui.visuals().dark_mode);
        ui.painter().hline(
            rows.left() + SIDE..=rows.right() - SIDE,
            y,
            egui::Stroke::new(2.5, accent),
        );
        ui.painter()
            .circle_filled(pos2(rows.left() + SIDE, y), 4.5, accent);
        ui.ctx().request_repaint();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::lists::keep_selected;
    use super::super::{ROW, virtual_rows};
    use super::*;
    use eframe::egui::{Context, Event, Modifiers, PointerButton, Pos2, RawInput};

    /// A list of the rows with these keys, in this order; `found` are those a search
    /// shows of them, if one is typed. Made as `ensure_rows` makes it while songs are
    /// being chosen.
    fn searched(state: &mut ListState, all: &[u64], found: Option<&[u64]>) {
        let rows = |keys: &[u64]| -> Vec<Row> {
            keys.iter()
                .map(|key| Row {
                    key: *key,
                    idx: *key as u32,
                })
                .collect()
        };
        state.rows = rows(found.unwrap_or(all));
        state.unsearched = found.map(|_| rows(all));
        let shown = state.rows.iter().map(|row| row.key).collect();
        keep_selected(&mut state.selection, &shown, state.unsearched.as_deref());
    }

    fn chosen(state: &ListState) -> Vec<u64> {
        chosen_rows(state).map(|row| row.key).collect()
    }

    /// Songs are chosen one search after another, as they come to mind: what was
    /// chosen before is chosen still while the search shows other songs, and after it.
    /// (Each search let go of everything it did not show: with "3 selected" on the
    /// screen, a second search began at none.)
    #[test]
    fn a_search_leaves_the_songs_that_were_chosen_before_it() {
        let all = [1, 2, 3, 4, 5];
        let mut state = ListState::default();
        searched(&mut state, &all, None);
        choose_all(&mut state.selection, &[Row { key: 4, idx: 4 }], true);
        // A search that finds others: one of them is chosen as well.
        searched(&mut state, &all, Some(&[1, 2]));
        assert_eq!(chosen(&state), [4]);
        state.selection.insert(1);
        // Another search, and none: the chosen songs come in the order of the list.
        searched(&mut state, &all, Some(&[5]));
        assert_eq!(chosen(&state), [1, 4]);
        searched(&mut state, &all, None);
        assert_eq!(chosen(&state), [1, 4]);
        // A song that has gone from the library is not chosen any more, whether the
        // search shows it or not.
        searched(&mut state, &[1, 2, 3, 5], Some(&[2]));
        assert_eq!(chosen(&state), [1]);
    }

    /// "Select all" and "Deselect" are about the songs that are shown: those of the
    /// search, while there is one.
    #[test]
    fn all_songs_are_all_that_are_shown() {
        let all = [1, 2, 3, 4];
        let mut state = ListState {
            selection: HashSet::from([3, 4]),
            ..Default::default()
        };
        searched(&mut state, &all, Some(&[1, 2]));
        // (As many are chosen as are shown, and they are others.)
        assert!(!all_chosen(&state.selection, &state.rows));
        choose_all(&mut state.selection, &state.rows, true);
        assert!(all_chosen(&state.selection, &state.rows));
        assert_eq!(chosen(&state), [1, 2, 3, 4]);
        choose_all(&mut state.selection, &state.rows, false);
        assert_eq!(chosen(&state), [3, 4]);
        // Without a search: all of the list, and nothing.
        searched(&mut state, &all, None);
        choose_all(&mut state.selection, &state.rows, true);
        assert!(all_chosen(&state.selection, &state.rows));
        choose_all(&mut state.selection, &state.rows, false);
        assert_eq!(chosen(&state), [0u64; 0]);
        // An empty list has nothing to deselect.
        assert!(!all_chosen(&state.selection, &[]));
    }

    /// A list whose rows are carried by their handles, as the queue draws it, on the
    /// screen of a phone.
    struct Carried {
        ctx: Context,
        phone: Phone,
        time: f64,
        /// Where the rows were drawn in the last pass that drew them.
        rows: Rect,
    }

    /// Where the handles are, from the left.
    const HANDLE_X: f32 = 370.0;

    impl Carried {
        /// The list of `keys`, drawn once.
        fn new(keys: &[u64]) -> Self {
            let mut list = Self {
                ctx: Context::default(),
                phone: Phone::new(),
                time: 0.0,
                rows: Rect::NOTHING,
            };
            list.pass(Vec::new(), Some(keys), false);
            list
        }

        /// One pass of the UI. With `keys` the list is drawn: those rows from its top,
        /// each with its handle, and the row that is carried is followed. Without,
        /// something else has the screen. What following the row said: the row that
        /// was let go of, and where it goes.
        fn pass(
            &mut self,
            events: Vec<Event>,
            keys: Option<&[u64]>,
            taken: bool,
        ) -> Option<(u64, usize)> {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 800.0))),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let (phone, drawn) = (&mut self.phone, &mut self.rows);
            let mut moved = None;
            let mut output = self.ctx.run_ui(input, |ui| {
                let Some(keys) = keys else {
                    return;
                };
                ui.spacing_mut().item_spacing.y = 0.0;
                let rows = virtual_rows(ui, "queue", keys.len(), ROW, |ui, index| {
                    let row = ui.max_rect();
                    let handle =
                        Rect::from_min_max(pos2(HANDLE_X - 17.0, row.top()), row.right_bottom());
                    phone.reorder_grip(
                        ui,
                        ReorderList::Queue,
                        keys[index],
                        index,
                        handle,
                        "Reorder",
                    );
                });
                *drawn = rows;
                moved = phone.follow_reorder(
                    ui,
                    ReorderList::Queue,
                    rows,
                    ROW,
                    keys.len(),
                    taken,
                    |index| keys.get(index).copied(),
                );
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            moved
        }

        /// The handle of the row at `index`.
        fn handle(&self, index: usize) -> Pos2 {
            pos2(HANDLE_X, self.rows.top() + (index as f32 + 0.5) * ROW)
        }

        /// A place in the gap before the row at `index` (after the last row, for the
        /// number of rows).
        fn gap(&self, index: usize) -> Pos2 {
            pos2(HANDLE_X, self.rows.top() + index as f32 * ROW + 2.0)
        }

        /// The row that is carried, and where it stands.
        fn carrying(&self) -> Option<(u64, usize)> {
            self.phone
                .reorder
                .map(|carried| (carried.key, carried.from))
        }
    }

    fn finger(at: Pos2, pressed: bool) -> Vec<Event> {
        vec![
            Event::PointerMoved(at),
            Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::default(),
            },
        ]
    }

    fn moved_to(at: Pos2) -> Vec<Event> {
        vec![Event::PointerMoved(at)]
    }

    /// A row taken by its handle and let go of in another gap goes there. (What the
    /// tests below are variations of.)
    #[test]
    fn a_row_is_carried_by_its_handle_to_the_gap_it_is_let_go_of_in() {
        let keys = [10, 11, 12, 13, 14];
        let mut list = Carried::new(&keys);
        assert_eq!(
            list.pass(finger(list.handle(2), true), Some(&keys), false),
            None
        );
        assert_eq!(list.carrying(), Some((12, 2)));
        assert_eq!(list.pass(moved_to(list.gap(0)), Some(&keys), false), None);
        assert_eq!(
            list.pass(finger(list.gap(0), false), Some(&keys), false),
            Some((12, 0)),
            "the third row goes to the top"
        );
        assert_eq!(list.carrying(), None);
        // Nothing is carried any more: the next passes move nothing.
        assert_eq!(list.pass(Vec::new(), Some(&keys), false), None);
    }

    /// The list changes under the finger (the row before the carried one leaves the
    /// queue): the row that is put down is the one that was taken, not the one that
    /// now stands where it stood.
    #[test]
    fn a_carried_row_is_the_same_row_when_the_list_changes_under_it() {
        let keys = [10, 11, 12, 13, 14];
        let mut list = Carried::new(&keys);
        list.pass(finger(list.handle(2), true), Some(&keys), false);
        list.pass(moved_to(list.gap(5)), Some(&keys), false);
        assert_eq!(list.carrying(), Some((12, 2)));
        // The first row goes: the carried one is the second now, and 13 the third.
        let fewer = [11, 12, 13, 14];
        assert_eq!(list.pass(moved_to(list.gap(4)), Some(&fewer), false), None);
        assert_eq!(list.carrying(), Some((12, 1)), "found where it stands now");
        assert_eq!(
            list.pass(finger(list.gap(4), false), Some(&fewer), false),
            Some((12, 3)),
            "the row that was taken goes to the end"
        );
    }

    /// The carried row itself leaves the list (its song is taken out of the queue
    /// from elsewhere): there is nothing to carry, and nothing is moved when the
    /// finger lets go.
    #[test]
    fn a_carried_row_that_is_gone_is_carried_no_more() {
        let keys = [10, 11, 12, 13, 14];
        let mut list = Carried::new(&keys);
        list.pass(finger(list.handle(2), true), Some(&keys), false);
        list.pass(moved_to(list.gap(0)), Some(&keys), false);
        let without = [10, 11, 13, 14];
        assert_eq!(
            list.pass(moved_to(list.gap(0)), Some(&without), false),
            None
        );
        assert_eq!(list.carrying(), None);
        assert_eq!(
            list.pass(finger(list.gap(0), false), Some(&without), false),
            None,
            "no other row is moved in its place"
        );
    }

    /// The list stops being drawn while a row is carried (the player with the queue
    /// is put away), and the finger lets go out of sight. When the list shows again
    /// nothing is put down: nobody is carrying anything.
    #[test]
    fn a_row_whose_list_is_no_longer_shown_is_carried_no_more() {
        let keys = [10, 11, 12, 13, 14];
        let mut list = Carried::new(&keys);
        list.pass(finger(list.handle(2), true), Some(&keys), false);
        list.pass(moved_to(list.gap(0)), Some(&keys), false);
        assert_eq!(list.carrying(), Some((12, 2)));
        // Something else has the screen; the finger is lifted there.
        list.pass(moved_to(list.gap(0)), None, false);
        list.pass(finger(list.gap(0), false), None, false);
        list.pass(Vec::new(), None, false);
        assert_eq!(
            list.pass(Vec::new(), Some(&keys), false),
            None,
            "the list shows again: no row is moved"
        );
        assert_eq!(list.carrying(), None);
        // And a row can be taken hold of again.
        list.pass(finger(list.handle(3), true), Some(&keys), false);
        assert_eq!(list.carrying(), Some((13, 3)));
    }

    /// A finger the system took put nothing down.
    #[test]
    fn a_carried_row_stays_when_the_system_takes_the_finger() {
        let keys = [10, 11, 12, 13, 14];
        let mut list = Carried::new(&keys);
        list.pass(finger(list.handle(2), true), Some(&keys), false);
        list.pass(moved_to(list.gap(0)), Some(&keys), false);
        assert_eq!(
            list.pass(finger(list.gap(0), false), Some(&keys), true),
            None
        );
        assert_eq!(list.carrying(), None);
    }

    /// A row carried in one list is not followed by another list that is drawn (two
    /// playlists, each on its page).
    #[test]
    fn a_row_is_carried_in_its_own_list_only() {
        let keys = [10, 11, 12];
        let mut list = Carried::new(&keys);
        list.pass(finger(list.handle(1), true), Some(&keys), false);
        assert!(list.phone.is_carried(ReorderList::Queue, 11));
        assert!(!list.phone.is_carried(ReorderList::Playlist(4), 11));
        let mut said = Some((0, 0));
        let rows = list.rows;
        let phone = &mut list.phone;
        let _ = list.ctx.run_ui(RawInput::default(), |ui| {
            said =
                phone.follow_reorder(ui, ReorderList::Playlist(4), rows, ROW, 3, false, |index| {
                    keys.get(index).copied()
                });
        });
        assert_eq!(said, None);
        assert!(phone.is_carried(ReorderList::Queue, 11), "still carried");
    }

    #[test]
    fn a_row_let_go_of_where_it_is_does_not_move() {
        // The gaps on either side of row 3 are 3 and 4.
        assert_eq!(drop_place(3, 3), None);
        assert_eq!(drop_place(3, 4), None);
    }

    #[test]
    fn a_row_goes_to_the_gap_it_is_let_go_of_in() {
        // Up: the gap's number is the place.
        assert_eq!(drop_place(3, 0), Some((3, 0)));
        assert_eq!(drop_place(3, 2), Some((3, 2)));
        // Down: the row itself no longer counts among those before the gap.
        assert_eq!(drop_place(3, 5), Some((3, 4)));
        assert_eq!(drop_place(0, 6), Some((0, 5)));
    }

    #[test]
    fn the_lists_whose_order_is_their_own_are_not_sorted() {
        assert!(sortable(&Nav::Songs));
        assert!(sortable(&Nav::Genre("Jazz".into())));
        assert!(sortable(&Nav::Composer("Bach".into())));
        assert!(selectable(&Nav::Composer("Bach".into())));
        assert!(!selectable(&Nav::Composers));
        assert!(!sortable(&Nav::Playlist(1)));
        assert!(!sortable(&Nav::Album(1)));
        assert!(!sortable(&Nav::Recent));
        // … but several of their songs can still be chosen.
        assert!(selectable(&Nav::Playlist(1)));
        assert!(selectable(&Nav::Album(1)));
        assert!(!selectable(&Nav::Albums));
    }

    #[test]
    fn every_order_of_the_sheet_is_named_and_starts_where_one_looks_first() {
        let s = &crate::i18n::KO;
        let choices = sort_choices(s);
        for (index, (key, label)) in choices.iter().enumerate() {
            assert!(!label.is_empty());
            assert!(
                choices[..index].iter().all(|(other, _)| other != key),
                "{key:?} twice"
            );
        }
        assert!(starts_ascending(SortKey::Title));
        assert!(!starts_ascending(SortKey::PlayCount));
        assert!(!starts_ascending(SortKey::DateAdded));
    }
}
