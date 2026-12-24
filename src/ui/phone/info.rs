//! What is known about one song, on a phone: the sheet that "Song Info" brings up.
//!
//! The same facts as the info panel on a desk (they come from the same place), laid out
//! as lines one below the other; what leads somewhere is tapped.
use super::super::icons::{self, Icon};
use super::super::panels::{credit_page, kilohertz, known_artist, role_label, signal_path_block};
use super::super::{Action, Nav, OneumApp, lists, theme};
use super::{SIDE, Sheet, font, held, in_library};
use crate::i18n::Strings;
use crate::library::details::Role;
use crate::model::Track;
use eframe::egui::{self, Align2, Rect, RichText, Sense, Ui, pos2, vec2};
use std::sync::Arc;

/// A line of the sheet: what it is and, at the right, what it says (on as many lines
/// as that needs). With `leads_on` it can be tapped; true when it was.
fn info_line(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    name: &str,
    value: &str,
    leads_on: bool,
) -> bool {
    let width = ui.available_width();
    let dim = theme::dim(ui);
    let color = if leads_on {
        theme::accent(ui.visuals().dark_mode)
    } else {
        ui.visuals().strong_text_color()
    };
    let name_galley = ui
        .painter()
        .layout_no_wrap(name.to_string(), font(14.0), dim);
    let name_width = if name.is_empty() {
        0.0
    } else {
        name_galley.size().x + 14.0
    };
    let arrow = if leads_on { 20.0 } else { 0.0 };
    let room = (width - 2.0 * SIDE - 4.0 - name_width - arrow).max(80.0);
    let galley = ui
        .painter()
        .layout(value.to_string(), font(15.0), color, room);
    let height = (galley.size().y + 18.0).max(40.0);
    let sense = if leads_on {
        Sense::click()
    } else {
        Sense::hover()
    };
    let rect = ui.allocate_space(vec2(width, height)).1;
    let response = ui.interact(rect, ui.scope_id().with(("info-line", id_salt)), sense);
    // (Painted, not written with widgets: a screen reader is told what it says.)
    let label = format!("{name} {value}");
    let role = if leads_on {
        egui::Role::Button
    } else {
        egui::Role::Label
    };
    response.widget_info(|| egui::WidgetInfo::labeled(role, true, label.trim()));
    if leads_on && held(ui, &response) {
        ui.painter()
            .rect_filled(rect, 0.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    ui.painter().galley(
        pos2(
            rect.left() + SIDE + 4.0,
            rect.center().y - name_galley.size().y / 2.0,
        ),
        name_galley,
        dim,
    );
    // With a name before it, the value stands at the right; alone, at the left.
    let right = rect.right() - SIDE - arrow;
    let x = if name.is_empty() {
        rect.left() + SIDE + 4.0
    } else {
        right - galley.size().x
    };
    ui.painter().galley(
        pos2(x, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    if leads_on {
        icons::paint(
            ui.painter(),
            Rect::from_center_size(
                pos2(rect.right() - SIDE - 6.0, rect.center().y),
                egui::Vec2::splat(14.0),
            ),
            Icon::Forward,
            ui.visuals().weak_text_color(),
        );
    }
    response.clicked()
}

/// The line of the song's album (none where it has no album): the way on to the
/// album's page, for a song the library has. True when it was tapped. (A song of a
/// media server is in no album of the library: its album is told, and leads nowhere.)
fn album_line(ui: &mut Ui, s: &Strings, track: &Track) -> bool {
    let leads_on = in_library(track);
    !track.album.is_empty() && info_line(ui, "album", s.col_album, &track.album, leads_on)
}

/// The lines of the song's genres, each under `name`: every one is a way to the other
/// songs of its kind, for a song the library has (it is one of them then; with a song
/// of a media server the library may have none of that kind). The genre that was
/// tapped.
fn genre_lines<'a>(ui: &mut Ui, name: &str, genres: &'a str, track: &Track) -> Option<&'a str> {
    let leads_on = in_library(track);
    let mut tapped = None;
    for genre in lists::genres(genres) {
        if info_line(ui, ("genre", genre), name, genre, leads_on) {
            tapped = Some(genre);
        }
    }
    tapped
}

/// What the lines below are about.
fn info_heading(ui: &mut Ui, text: &str) {
    ui.add_space(16.0);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Heading, true, text));
    ui.painter().text(
        pos2(rect.left() + SIDE + 4.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        theme::semibold(13.0),
        theme::dim(ui),
    );
}

impl OneumApp {
    /// The lines of the "Song Info" sheet: where the song belongs (ways on to its
    /// album, artist and genres), what the library and the file say about it, who made
    /// it, the same song elsewhere in the library, and what is done to its sound while
    /// it plays. True when a line led somewhere and the sheet is done with.
    pub(super) fn phone_info(
        &mut self,
        ui: &mut Ui,
        track: &Arc<Track>,
        actions: &mut Vec<Action>,
    ) -> bool {
        let s = self.s();
        // What the file says beyond what the library keeps is read in the background:
        // those lines join the others a moment later.
        let details = self.extras_of(track, false);
        let versions = self.other_versions_of(track.id);
        let snapshot = self.snapshot.clone();
        let mut close = false;
        if !track.available {
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
            ui.painter().text(
                pos2(rect.left() + SIDE + 4.0, rect.center().y),
                Align2::LEFT_CENTER,
                s.info_missing,
                font(15.0),
                ui.visuals().warn_fg_color,
            );
        }
        if album_line(ui, s, track) {
            actions.push(Action::Go(Nav::Album(track.album_key)));
            close = true;
        }
        if !track.artist.is_empty() {
            // Only a name the library has as an artist leads somewhere.
            let known = known_artist(&snapshot, &track.artist)
                .or_else(|| known_artist(&snapshot, &track.album_artist));
            let leads_on = known.is_some();
            if info_line(ui, "artist", s.col_artist, &track.artist, leads_on)
                && let Some(known) = known
            {
                actions.push(Action::Go(Nav::Artist(known)));
                close = true;
            }
        }
        // The listener's stars: shown, and set by pressing one.
        if !crate::library::Library::is_remote(track.id) {
            ui.add_space(6.0);
            let mut chosen = None;
            ui.horizontal(|ui| {
                ui.add_space(super::SIDE + 4.0);
                ui.label(RichText::new(s.col_rating).color(theme::dim(ui)));
                ui.add_space(12.0);
                chosen = crate::ui::widgets::stars(ui, track.rating, 24.0, Some(s.col_rating));
            });
            ui.add_space(6.0);
            if let Some(stars) = chosen {
                actions.push(Action::SetRating(vec![track.id], stars));
            }
        }
        let rows = self.info_rows(track, details.as_deref());
        for (index, (name, value)) in rows.into_iter().enumerate() {
            if name == s.info_genre {
                if let Some(genre) = genre_lines(ui, name, &value, track) {
                    actions.push(Action::Go(Nav::Genre(genre.to_string())));
                    close = true;
                }
            } else {
                info_line(ui, ("row", index), name, &value, false);
            }
        }
        // Who wrote, played and produced it.
        if let Some(details) = details.as_ref().filter(|d| !d.credits.is_empty()) {
            info_heading(ui, s.info_credits);
            for (index, credit) in details.credits.iter().enumerate() {
                let role = role_label(s, credit.role);
                let page_of = |name: &str| {
                    credit_page(track, credit.role, name)
                        .or_else(|| known_artist(&snapshot, name).map(Nav::Artist))
                };
                // A line leads to one place: names that lead to several have a line each.
                let lines: Vec<(String, Option<Nav>)> = match credit.names.as_slice() {
                    [only] => vec![(only.clone(), page_of(only))],
                    several if credit.role == Role::Composer => several
                        .iter()
                        .map(|name| (name.clone(), page_of(name)))
                        .collect(),
                    several => vec![(several.join(", "), None)],
                };
                for (line, (names, page)) in lines.into_iter().enumerate() {
                    if info_line(ui, ("credit", index, line), role, &names, page.is_some())
                        && let Some(page) = page
                    {
                        actions.push(Action::Go(page));
                        close = true;
                    }
                }
            }
        }
        // The same song elsewhere in the library: another album, another format.
        if !versions.is_empty() {
            info_heading(ui, s.info_versions);
            for other in &versions {
                let album = if other.album.is_empty() {
                    s.unknown_album
                } else {
                    other.album.as_str()
                };
                let mut what = format!(
                    "{album} · {} · {}",
                    other.codec,
                    kilohertz(other.sample_rate)
                );
                if let Some(bits) = other.bit_depth {
                    what = format!("{what} · {bits} bit");
                }
                if info_line(ui, ("version", other.id), "", &what, true) {
                    self.phone.sheet = Some(Sheet::Info(other.id));
                }
            }
            if info_line(ui, ("compare", track.id), "", self.s().dup_compare, true) {
                self.open_duplicates(Some(track.id));
            }
        }
        // What the listener corrected of the song in the library, and what
        // the file says.
        if let Some(file) = self.core.library.file_text(track.id) {
            info_heading(ui, self.s().info_corrected);
            for (index, line) in self
                .lang
                .file_text_lines(&file, track)
                .into_iter()
                .enumerate()
            {
                info_line(ui, ("corrected", index as i64), "", &line, false);
            }
        }
        // What the engine does with the song while it is the one playing.
        if let Some(path) = self.signal_path().filter(|path| path.track_id == track.id) {
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                ui.add_space(SIDE + 4.0);
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width() - SIDE);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    signal_path_block(ui, s, &path);
                });
            });
        }
        info_heading(ui, s.info_file);
        let file = track
            .file()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.add_space(SIDE + 4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(file)
                        .font(font(14.0))
                        .color(ui.visuals().text_color()),
                )
                .wrap(),
            );
        });
        // Where a file manager can show it: the folder it is in, and the way there.
        // (Not for a song of a media server: it is in no folder of the phone.)
        if crate::platform::PHONE_FILE_MANAGER
            && !crate::library::Library::is_remote(track.id)
            && let Some(folder) = track.file().parent()
        {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.add_space(SIDE + 4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(folder.display().to_string())
                            .font(font(12.0))
                            .color(theme::dim(ui)),
                    )
                    .wrap(),
                );
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add_space(SIDE + 4.0);
                if ui.button(s.show_in_finder).clicked() {
                    actions.push(Action::Reveal(track.id));
                }
            });
        }
        ui.add_space(8.0);
        close
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::test_track;
    use eframe::egui::{Context, Event, Modifiers, PointerButton, Pos2, RawInput, accesskit};

    /// The lines of a song's album and genres on the screen of a phone.
    struct Lines {
        ctx: Context,
        time: f64,
    }

    /// What a pass showed and did: the lines as a screen reader is told of them (as
    /// what leads on, or as what only says something), each with its middle, and what
    /// was tapped.
    #[derive(Debug, Default)]
    struct Pass {
        lead_on: Vec<(String, Pos2)>,
        only_say: Vec<(String, Pos2)>,
        album: bool,
        genre: Option<String>,
    }

    impl Pass {
        fn words(lines: &[(String, Pos2)]) -> Vec<&str> {
            lines.iter().map(|(words, _)| words.as_str()).collect()
        }
    }

    impl Lines {
        fn new() -> Self {
            let ctx = Context::default();
            ctx.enable_accesskit();
            Self { ctx, time: 0.0 }
        }

        fn pass(&mut self, events: Vec<Event>, track: &Track) -> Pass {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 800.0))),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let mut said = Pass::default();
            let mut output = self.ctx.run_ui(input, |ui| {
                said.album = album_line(ui, &crate::i18n::EN, track);
                said.genre = genre_lines(ui, "Genre", &track.genre, track).map(str::to_owned);
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            let update = output
                .platform_output
                .accesskit_update
                .take()
                .expect("an accessibility tree");
            for (_, node) in &update.nodes {
                let Some(bounds) = node.bounds() else {
                    continue;
                };
                let middle = pos2(
                    ((bounds.x0 + bounds.x1) / 2.0) as f32,
                    ((bounds.y0 + bounds.y1) / 2.0) as f32,
                );
                match node.role() {
                    accesskit::Role::Button => {
                        let words = node.label().unwrap_or_default().to_string();
                        said.lead_on.push((words, middle));
                    }
                    accesskit::Role::Label => {
                        let words = node.value().unwrap_or_default().to_string();
                        said.only_say.push((words, middle));
                    }
                    _ => {}
                }
            }
            // (The tree names its nodes in no order: from the top of the screen.)
            for lines in [&mut said.lead_on, &mut said.only_say] {
                lines.sort_by(|(_, a), (_, b)| a.y.total_cmp(&b.y));
            }
            said
        }

        /// A finger goes down at `at` and up again.
        fn tap(&mut self, at: Pos2, track: &Track) -> Pass {
            let finger = |pressed| {
                vec![
                    Event::PointerMoved(at),
                    Event::PointerButton {
                        pos: at,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::default(),
                    },
                ]
            };
            self.pass(finger(true), track);
            let lifted = self.pass(finger(false), track);
            self.pass(vec![Event::PointerGone], track);
            lifted
        }
    }

    /// The album and the genres of a song lead to their pages in the library. Not
    /// those of a song of a media server: it is in no album of the library and among
    /// no genre's songs, the page would be an empty one. They are told as what the
    /// song is of, and a tap on them does nothing.
    #[test]
    fn the_album_and_the_genres_of_a_song_of_a_media_server_lead_nowhere() {
        let of = |id| {
            let mut track = test_track(id);
            track.album = "Kind of Blue".into();
            track.genre = "Jazz; Modal".into();
            track
        };
        let told = ["Album Kind of Blue", "Genre Jazz", "Genre Modal"];
        // A song of the library: each line is a way on.
        let own = of(7);
        let mut lines = Lines::new();
        let shown = lines.pass(Vec::new(), &own);
        assert_eq!(Pass::words(&shown.lead_on), told);
        assert!(lines.tap(shown.lead_on[0].1, &own).album);
        assert_eq!(
            lines.tap(shown.lead_on[2].1, &own).genre.as_deref(),
            Some("Modal")
        );
        // A song of a media server (those have ids below zero).
        let server = of(-7);
        assert!(crate::library::Library::is_remote(server.id));
        let mut lines = Lines::new();
        let shown = lines.pass(Vec::new(), &server);
        assert_eq!(Pass::words(&shown.lead_on), [""; 0], "nothing leads on");
        assert_eq!(Pass::words(&shown.only_say), told);
        for (words, at) in &shown.only_say {
            let tapped = lines.tap(*at, &server);
            assert!(!tapped.album && tapped.genre.is_none(), "{words}");
        }
    }
}
