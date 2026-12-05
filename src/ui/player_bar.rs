//! The bottom bar: current track, transport controls, seek bar and volume.
//!
//! The bar is split into three zones with fixed proportions so the transport controls
//! stay where they are regardless of title length or window width.
use super::icons::Icon;
use super::{Nav, OneumApp, next_repeat, theme, widgets};
use crate::i18n::format_time;
use crate::playback::{Command, ItemId, PlayState, RepeatMode};
use eframe::egui::{self, Align, Layout, RichText, Sense, Ui, UiBuilder};
use std::time::{Duration, Instant};

const ART_SIZE: f32 = 52.0;

impl OneumApp {
    pub(super) fn player_bar(&mut self, ui: &mut Ui) {
        let frame = egui::Frame::new()
            .fill(theme::chrome_fill(ui))
            .inner_margin(egui::Margin::symmetric(12, 8));
        egui::Panel::bottom("player-bar")
            .frame(frame)
            .exact_size(theme::PLAYER_BAR_HEIGHT)
            .show(ui, |ui| {
                let full = ui.available_rect_before_wrap();
                let side = (full.width() * 0.27).clamp(170.0, 340.0);
                let left = egui::Rect::from_min_max(
                    full.min,
                    egui::pos2(full.left() + side, full.bottom()),
                );
                let right =
                    egui::Rect::from_min_max(egui::pos2(full.right() - side, full.top()), full.max);
                let centre = egui::Rect::from_min_max(
                    egui::pos2(left.right() + 12.0, full.top()),
                    egui::pos2(right.left() - 12.0, full.bottom()),
                );
                ui.allocate_rect(full, Sense::hover());
                let mut left_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(left)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                self.now_playing(&mut left_ui);
                let mut centre_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(centre)
                        .layout(Layout::top_down(Align::Center)),
                );
                self.transport(&mut centre_ui);
                let mut right_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(right)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                self.volume_controls(&mut right_ui);
            });
    }

    /// Cover, title and artist of the current track. Clicking the cover opens the album,
    /// clicking the title shows the track in the song list.
    fn now_playing(&mut self, ui: &mut Ui) {
        let s = self.s();
        let track = self
            .player
            .current
            .and_then(|c| self.track(c.track_id))
            .cloned();
        let dim = theme::dim(ui);
        let (rect, art_response) =
            ui.allocate_exact_size(egui::Vec2::splat(ART_SIZE), Sense::click());
        let texture = self
            .art
            .get(track.as_ref().and_then(|t| t.art_id.as_deref()), false);
        widgets::art(ui, rect, texture, 6.0);
        let Some(track) = track else {
            ui.add_space(4.0);
            ui.label(RichText::new(s.nothing_playing).color(dim));
            return;
        };
        let album = if track.album.is_empty() {
            s.unknown_album
        } else {
            track.album.as_str()
        };
        // (A button to a screen reader, named for where it goes.)
        let named = format!("{}: {album}", s.go_to_album);
        art_response
            .widget_info(move || egui::WidgetInfo::labeled(egui::Role::Button, true, &named));
        if art_response.on_hover_text(album).clicked() {
            // (From the mini player: the full window comes back to show it.)
            self.mini_toggle |= self.mini.is_some();
            self.go(Nav::Album(track.album_key));
        }
        ui.add_space(2.0);
        let mut go_to_track = false;
        ui.vertical(|ui| {
            ui.add_space((ui.available_height() - 36.0).max(0.0) / 2.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            let title = RichText::new(&track.title)
                .font(theme::semibold(13.5))
                .color(ui.visuals().strong_text_color());
            let response = ui.add(egui::Label::new(title).truncate().sense(Sense::click()));
            go_to_track = response.clicked();
            let artist = if track.artist.is_empty() {
                s.unknown_artist
            } else {
                &track.artist
            };
            let line = if track.album.is_empty() {
                artist.to_string()
            } else {
                format!("{artist} — {}", track.album)
            };
            widgets::truncated(ui, RichText::new(line).small().color(dim));
        });
        if go_to_track {
            self.mini_toggle |= self.mini.is_some();
            self.go_to_current();
        }
    }

    fn transport(&mut self, ui: &mut Ui) {
        let s = self.s();
        let player = self.core.player.clone();
        let dim = theme::dim(ui);
        let current = self.player.current;
        ui.spacing_mut().item_spacing.y = 2.0;
        // Buttons, centred as a group.
        let group_width = 28.0 + 30.0 + 36.0 + 30.0 + 28.0 + 4.0 * 10.0;
        ui.allocate_ui_with_layout(
            egui::vec2(group_width, 36.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let shuffle_label = if self.player.shuffle {
                    s.shuffle_on
                } else {
                    s.shuffle
                };
                if widgets::icon_button(
                    ui,
                    Icon::Shuffle,
                    &with_keys(shuffle_label, "⌘S"),
                    28.0,
                    self.player.shuffle,
                )
                .clicked()
                {
                    player.send(Command::SetShuffle(!self.player.shuffle));
                }
                if widgets::icon_button(
                    ui,
                    Icon::Previous,
                    &with_keys(s.previous_track, "⌘←"),
                    30.0,
                    false,
                )
                .clicked()
                {
                    player.send(Command::Previous);
                }
                let playing = matches!(
                    self.player.state,
                    PlayState::Playing | PlayState::Loading | PlayState::Seeking
                );
                let (icon, label) = if playing {
                    (Icon::Pause, s.pause)
                } else {
                    (Icon::Play, s.play)
                };
                let stop_after = self.player.stop_after_current;
                let hint = if stop_after {
                    format!("{label} (Space)\n{}", s.stop_after_current_on)
                } else {
                    format!("{label} (Space)")
                };
                let play = widgets::primary_icon_button(ui, icon, &hint, 36.0);
                if play.clicked() {
                    player.send(Command::TogglePlayPause);
                }
                play.context_menu(|ui| {
                    let mut on = stop_after;
                    if ui
                        .add_enabled(
                            self.player.current.is_some(),
                            egui::Checkbox::new(&mut on, s.menu_stop_after_current),
                        )
                        .changed()
                    {
                        player.send(Command::SetStopAfterCurrent(on));
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            self.player.current.is_some(),
                            egui::Button::new(self.section_step()),
                        )
                        .clicked()
                    {
                        player.send(Command::MarkSection);
                        ui.close();
                    }
                    ui.menu_button(s.menu_sleep_timer, |ui| {
                        for (minutes, label) in [
                            (15, s.sleep_15),
                            (30, s.sleep_30),
                            (45, s.sleep_45),
                            (60, s.sleep_60),
                            (90, s.sleep_90),
                        ] {
                            if ui.button(label).clicked() {
                                player.send(Command::SetSleepTimer(Some(Duration::from_secs(
                                    minutes * 60,
                                ))));
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui
                            .add_enabled(
                                self.player.sleep_at.is_some(),
                                egui::Button::new(s.sleep_off),
                            )
                            .clicked()
                        {
                            player.send(Command::SetSleepTimer(None));
                            ui.close();
                        }
                    });
                });
                if widgets::icon_button(ui, Icon::Next, &with_keys(s.next_track, "⌘→"), 30.0, false)
                    .clicked()
                {
                    player.send(Command::Next);
                }
                let (icon, label) = match self.player.repeat {
                    RepeatMode::Off => (Icon::Repeat, s.repeat_off),
                    RepeatMode::All => (Icon::Repeat, s.repeat_all),
                    RepeatMode::One => (Icon::RepeatOne, s.repeat_one),
                };
                let active = self.player.repeat != RepeatMode::Off;
                if widgets::icon_button(ui, icon, &with_keys(label, "⌘⇧R"), 28.0, active).clicked()
                {
                    player.send(Command::SetRepeat(next_repeat(self.player.repeat)));
                }
            },
        );
        // Seek bar with elapsed / total time.
        ui.horizontal(|ui| {
            let mut bar = self.seek_bar(ui.ctx());
            let duration_s = bar.duration_s;
            // "1:02:03" needs more room than "4:05" (a song of unknown length can
            // have played that long, too).
            let remaining = self.settings.show_remaining_time;
            let time_width = if duration_s.max(bar.shown_s) >= 3600.0 {
                56.0
            } else {
                40.0
            } + if remaining { 6.0 } else { 0.0 };
            ui.allocate_ui_with_layout(
                egui::vec2(time_width, 18.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new(format_time((bar.shown_s * 1000.0) as u64))
                            .small()
                            .color(dim),
                    );
                },
            );
            ui.spacing_mut().slider_width = (ui.available_width() - time_width - 12.0).max(60.0);
            let response = self.seek_slider(ui, &mut bar);
            // The section that is marked for repeating: its ends, on the rail.
            if let Some(section) = self.player.section
                && duration_s > 0.0
            {
                section_marks(ui, response.rect, section, duration_s);
            }
            // Where a click would land, while pointing at the rail.
            if bar.enabled
                && !response.dragged()
                && let Some(pointer) = response.hover_pos()
            {
                let rail = response.rect;
                let fraction = ((pointer.x - rail.left()) / rail.width().max(1.0)).clamp(0.0, 1.0);
                let at = f64::from(fraction) * duration_s;
                response
                    .clone()
                    .on_hover_text_at_pointer(format_time((at * 1000.0) as u64));
            }
            ui.allocate_ui_with_layout(
                egui::vec2(time_width, 18.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    // Click to switch between the total length and the time left.
                    let text = length_text(
                        current.map(|current| current.duration_ms),
                        bar.shown_s,
                        remaining,
                    );
                    let hint = if remaining {
                        s.time_total_hint
                    } else {
                        s.time_remaining_hint
                    };
                    let label = egui::Label::new(RichText::new(text).small().color(dim))
                        .sense(Sense::click());
                    if ui.add(label).on_hover_text(hint).clicked() {
                        self.settings.show_remaining_time = !remaining;
                    }
                },
            );
        });
    }

    /// The seek bar of the song that plays, in this pass: where its thumb stands and
    /// whether it can be moved (see [`SeekBar`]). The same for the player bar of the
    /// window and for a phone's player, which share what the pointer holds.
    pub(super) fn seek_bar(&mut self, ctx: &egui::Context) -> SeekBar {
        let song = self.player.current.map(|current| SeekSong {
            item: current.item_id,
            duration_s: current.duration_ms as f64 / 1000.0,
            live_s: self.player.position_now_ms() as f64 / 1000.0,
        });
        // After a seek the snapshot still shows the old position for a moment; keep
        // the thumb where the listener put it until the player has caught up.
        let live_s = song.map_or(0.0, |song| song.live_s);
        if let Some((target, since)) = self.seek_pending
            && ((live_s - target).abs() < 1.5 || since.elapsed() > Duration::from_millis(1500))
        {
            self.seek_pending = None;
        }
        let pending = self.seek_pending.map(|(target, _)| target);
        SeekBar::begin(&mut self.seek_drag, song, pending, ctx.cumulative_pass_nr())
    }

    /// The slider of `bar`. The song is sent where the listener lets go of the thumb
    /// (or steps to with the keyboard).
    pub(super) fn seek_slider(&mut self, ui: &mut Ui, bar: &mut SeekBar) -> egui::Response {
        let name = self.s().seek_bar;
        let (response, seek_to) = bar.slider(ui, &mut self.seek_drag, self.touch_taken, name);
        if let Some(to) = seek_to {
            self.core.player.send(Command::SeekTo((to * 1000.0) as u64));
            self.seek_pending = Some((to, Instant::now()));
        }
        response
    }

    fn volume_controls(&mut self, ui: &mut Ui) {
        let s = self.s();
        let player = self.core.player.clone();
        // At the very right: the way to the mini player, and from it back.
        let mini = self.mini.is_some();
        let label = if mini { s.mini_leave } else { s.mini_enter };
        if widgets::icon_button(ui, Icon::Window, label, 18.0, mini).clicked() {
            self.mini_toggle = true;
        }
        let mut volume = self.player.volume;
        ui.spacing_mut().slider_width = (ui.available_width() - 44.0).clamp(60.0, 120.0);
        let response = ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false));
        response.widget_info(|| egui::WidgetInfo::slider(true, f64::from(volume), s.volume));
        if response.changed() {
            player.send(Command::SetVolume(volume));
            self.player.volume = volume;
        }
        let muted = volume <= 0.001;
        let (icon, label) = if muted {
            (Icon::VolumeMuted, s.unmute)
        } else {
            (Icon::Volume, s.mute)
        };
        if widgets::icon_button(ui, icon, &with_keys(label, "⌘⇧M"), 26.0, false).clicked() {
            self.toggle_mute();
        }
        // The sleep timer, while one is running: the time left; a click switches it off.
        if let Some(at) = self.player.sleep_at {
            let left = at.saturating_duration_since(Instant::now()).as_secs();
            let text = RichText::new(format!("{}:{:02}", left / 60, left % 60))
                .small()
                .color(theme::accent(ui.visuals().dark_mode));
            // Right to left: the time first, then the clock in front of it.
            let label = ui
                .add(egui::Label::new(text).sense(Sense::click()))
                .on_hover_text(s.sleep_cancel_hint);
            let (clock, _) = ui.allocate_exact_size(egui::Vec2::splat(13.0), Sense::hover());
            super::icons::paint(
                ui.painter(),
                clock,
                Icon::Clock,
                theme::accent(ui.visuals().dark_mode),
            );
            if label.clicked() {
                player.send(Command::SetSleepTimer(None));
            }
            // The seconds count down without any input.
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        // The section of the song that is marked for repeating: said in words; a click
        // gives it up.
        if let Some(words) = self.section_words() {
            let text = RichText::new(words)
                .small()
                .color(theme::accent(ui.visuals().dark_mode));
            let label = ui
                .add(egui::Label::new(text).sense(Sense::click()))
                .on_hover_text(s.section_cancel_hint);
            if label.clicked() {
                player.send(Command::ClearSection);
            }
        }
        // Another speed than the songs' own, while it is set: a click sets it back.
        if self.player.speed_percent != 100 {
            let text = RichText::new(crate::i18n::Lang::speed_label(self.player.speed_percent))
                .small()
                .color(theme::accent(ui.visuals().dark_mode));
            let label = ui
                .add(egui::Label::new(text).sense(Sense::click()))
                .on_hover_text(s.speed_cancel_hint);
            if label.clicked() {
                self.settings.speed_percent = 100;
                player.send(Command::SetSpeed(100));
            }
        }
        // "Stop after this song", while it is set: said in words (a mark on the play
        // button read as a drawing fault); a click takes it back.
        if self.player.stop_after_current {
            let text = RichText::new(s.stop_after_short)
                .small()
                .color(theme::accent(ui.visuals().dark_mode));
            let label = ui
                .add(egui::Label::new(text).sense(Sense::click()))
                .on_hover_text(s.stop_after_cancel_hint);
            if label.clicked() {
                player.send(Command::SetStopAfterCurrent(false));
            }
        }
    }
}

/// The thumb of a seek bar while the pointer holds it. The song goes where it is let
/// go; until then it plays on, and the bar shows where the thumb is held.
///
/// A thumb is held in one song, by a bar that is drawn and can be moved. It is given
/// up, and the song sent nowhere, when that is no longer so (another entry of the
/// queue plays, nothing plays, the bar was not drawn in a pass) and when the drag ends
/// without the pointer letting go of its own accord (Escape, a touch the system took).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SeekDrag {
    /// The entry of the queue whose song the thumb is held in.
    item: ItemId,
    /// Where it is held, in seconds.
    at_s: f64,
    /// The pass in which the bar last followed the pointer: the one before this one
    /// while the drag goes on. (A bar that is not drawn does not see the drag end.)
    pass: u64,
}

/// The song a seek bar is of in one pass, as the player tells it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SeekSong {
    /// Its entry in the queue.
    pub item: ItemId,
    /// Its length in seconds; 0 when that is not known.
    pub duration_s: f64,
    /// Where it is, in seconds.
    pub live_s: f64,
}

/// A seek bar in one pass: where its thumb stands, and whether it can be moved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SeekBar {
    /// The time gone, as the bar shows it, in seconds.
    pub shown_s: f64,
    /// The song's length in seconds; 0 when that is not known.
    pub duration_s: f64,
    pub enabled: bool,
    item: Option<ItemId>,
    pass: u64,
}

impl SeekBar {
    /// The bar of `song` (what plays, if anything) in the pass numbered `pass`. `drag`
    /// is the thumb as the pointer held it in the pass before: it is given up here
    /// when it cannot be held any more (see [`SeekDrag`]). `pending_s` is where the
    /// song was sent a moment ago, while the player is not there yet.
    pub(super) fn begin(
        drag: &mut Option<SeekDrag>,
        song: Option<SeekSong>,
        pending_s: Option<f64>,
        pass: u64,
    ) -> Self {
        let duration_s = song.map_or(0.0, |song| song.duration_s.max(0.0));
        // A song whose length is not known has no places to send it to.
        let enabled = song.is_some() && duration_s > 0.0;
        *drag = drag.filter(|held| {
            enabled
                && song.is_some_and(|song| song.item == held.item)
                && pass.wrapping_sub(held.pass) <= 1
        });
        let live_s = song.map_or(0.0, |song| song.live_s);
        let shown_s = if enabled {
            drag.map(|held| held.at_s)
                .or(pending_s)
                .unwrap_or(live_s)
                .clamp(0.0, duration_s)
        } else {
            // The time gone is told all the same (it has no end to keep within).
            live_s.max(0.0)
        };
        Self {
            shown_s,
            duration_s,
            enabled,
            item: song.map(|song| song.item),
            pass,
        }
    }

    /// The bar's slider. Follows the pointer that holds its thumb (in `drag`) and
    /// returns, beside the slider's response, where the song is to go now, in seconds:
    /// where the thumb was let go, or a step made with the keyboard or by a screen
    /// reader. `taken`: the system took the touch that is let go of in this pass.
    /// `name` is the bar's name for a screen reader.
    pub(super) fn slider(
        &mut self,
        ui: &mut Ui,
        drag: &mut Option<SeekDrag>,
        taken: bool,
        name: &str,
    ) -> (egui::Response, Option<f64>) {
        // (A bar that cannot be moved is given no time gone: it has no rail to put
        // it on, and the slider would report the value it cut to its range as set.)
        let mut value = if self.enabled { self.shown_s } else { 0.0 };
        let slider =
            egui::Slider::new(&mut value, 0.0..=self.duration_s.max(0.001)).show_value(false);
        let response = ui.add_enabled(self.enabled, slider);
        response.widget_info(|| egui::WidgetInfo::slider(true, value, name));
        let mut seek_to = None;
        match self.item.filter(|_| self.enabled) {
            // (What the pointer does to a bar that cannot be moved counts for nothing.)
            None => {}
            Some(item) if response.drag_started() => {
                *drag = Some(SeekDrag {
                    item,
                    at_s: value,
                    pass: self.pass,
                });
            }
            Some(_) if response.dragged() => {
                // (Not a thumb that was given up while the pointer stayed down.)
                if let Some(held) = drag.as_mut() {
                    held.at_s = value;
                    held.pass = self.pass;
                }
            }
            Some(_) if response.drag_stopped() => {
                // Let go: the song goes there. Unless the drag ended another way:
                // Escape gives it up, and a finger the system took chose no place.
                let let_go = ui.input(|input| {
                    input.pointer.any_released() && !input.key_pressed(egui::Key::Escape)
                });
                if drag.take().is_some() && let_go && !taken {
                    seek_to = Some(value);
                }
            }
            Some(_) if response.changed() => {
                // A step with the keyboard, or a screen reader's.
                *drag = None;
                seek_to = Some(value);
            }
            Some(_) => *drag = None,
        }
        if let Some(held) = drag {
            self.shown_s = held.at_s;
        } else {
            if let Some(to) = seek_to {
                self.shown_s = to;
            }
            // The thumb was given up while the pointer stayed down on the bar: the
            // pointer lets go of it too, or the thumb would follow it to no end.
            if ui.ctx().dragged_id() == Some(response.id) {
                ui.ctx().stop_dragging();
                ui.ctx().request_repaint();
            }
        }
        (response, seek_to)
    }
}

/// What stands at the far end of a seek bar: the whole length of the song that plays
/// (`duration_ms`), or with `remaining` what is left of it after `shown_s` seconds. A
/// song whose length is not known (0) has neither, and gets a dash; with no song the
/// bar reads from nought to nought.
pub(super) fn length_text(duration_ms: Option<u64>, shown_s: f64, remaining: bool) -> String {
    match duration_ms {
        Some(0) => "—".to_string(),
        Some(total) if remaining => {
            let left = total.saturating_sub((shown_s * 1000.0) as u64);
            format!("-{}", format_time(left))
        }
        total => format_time(total.unwrap_or(0)),
    }
}

/// The ends of the section that is marked for repeating, on the rail of a seek bar
/// (`rail`: the slider's rectangle; the thumb's travel is a little shorter than it,
/// which a mark of two points' width does not show).
pub(super) fn section_marks(
    ui: &Ui,
    rail: egui::Rect,
    section: crate::playback::SectionRepeat,
    duration_s: f64,
) {
    let accent = theme::accent(ui.visuals().dark_mode);
    let x_of = |ms: u64| {
        let fraction = (ms as f64 / 1000.0 / duration_s).clamp(0.0, 1.0) as f32;
        rail.left() + fraction * rail.width()
    };
    let from = x_of(section.from_ms);
    let mark = |x: f32| {
        ui.painter().rect_filled(
            egui::Rect::from_center_size(
                egui::pos2(x, rail.center().y),
                egui::vec2(2.0, rail.height().min(14.0)),
            ),
            1.0,
            accent,
        );
    };
    mark(from);
    if let Some(to) = section.to_ms {
        let to = x_of(to);
        mark(to);
        // What lies between them, as a faint band behind the thumb's line.
        ui.painter().rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(from, rail.center().y - 1.5),
                egui::pos2(to, rail.center().y + 1.5),
            ),
            0.0,
            accent.gamma_multiply(0.45),
        );
    }
}

/// A control's name with the keys that do the same, named as this system's keyboard
/// has them ("Next (⌘→)" on a Mac, "Next (Ctrl+→)" elsewhere).
fn with_keys(label: &str, keys: &str) -> String {
    format!("{label} ({})", crate::platform::key_names(keys))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect};
    use eframe::egui::{pos2, vec2};

    /// How long the songs of these tests are, in seconds.
    const LENGTH_S: f64 = 200.0;

    /// A song of the usual length that is `live_s` seconds in.
    fn song(item: ItemId, live_s: f64) -> Option<SeekSong> {
        Some(SeekSong {
            item,
            duration_s: LENGTH_S,
            live_s,
        })
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// A seek bar on a screen of its own, and what the app keeps for it.
    struct Bar {
        ctx: Context,
        time: f64,
        drag: Option<SeekDrag>,
        /// What the player says of the song that plays.
        song: Option<SeekSong>,
        /// Where the song was sent, in seconds.
        seeks: Vec<f64>,
        /// What the bar showed in the last pass it was drawn in.
        shown_s: f64,
        enabled: bool,
        rail: Rect,
    }

    impl Bar {
        fn new(song: Option<SeekSong>) -> Self {
            let mut bar = Self {
                ctx: Context::default(),
                time: 0.0,
                drag: None,
                song,
                seeks: Vec::new(),
                shown_s: f64::NAN,
                enabled: false,
                rail: Rect::NOTHING,
            };
            bar.pass(Vec::new());
            bar
        }

        /// One pass, 50 ms after the one before, in which the bar is `drawn` or not;
        /// `taken`: the system took the touch that is let go of in it.
        fn run(&mut self, events: Vec<Event>, drawn: bool, taken: bool) {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let Self {
                ctx,
                drag,
                song,
                seeks,
                shown_s,
                enabled,
                rail,
                ..
            } = self;
            let mut output = ctx.run_ui(input, |ui| {
                if !drawn {
                    return;
                }
                ui.spacing_mut().slider_width = 300.0;
                let pass = ui.ctx().cumulative_pass_nr();
                let mut bar = SeekBar::begin(drag, *song, None, pass);
                let (response, seek_to) = bar.slider(ui, drag, taken, "Playback position");
                *rail = response.rect;
                *shown_s = bar.shown_s;
                *enabled = bar.enabled;
                seeks.extend(seek_to);
            });
            output.textures_delta.clear();
        }

        fn pass(&mut self, events: Vec<Event>) {
            self.run(events, true, false);
        }

        /// The place on the rail this share of the way along it.
        fn at(&self, share: f32) -> Pos2 {
            pos2(
                self.rail.left() + share * self.rail.width(),
                self.rail.center().y,
            )
        }

        fn press(&mut self, share: f32) {
            let at = self.at(share);
            self.pass(vec![Event::PointerMoved(at), button(at, true)]);
        }

        fn move_to(&mut self, share: f32) {
            let at = self.at(share);
            self.pass(vec![Event::PointerMoved(at)]);
        }

        fn release(&mut self, share: f32) {
            let at = self.at(share);
            self.pass(vec![button(at, false)]);
        }

        /// The thumb is taken at a quarter of the rail and held at three quarters.
        fn hold(&mut self) {
            self.press(0.25);
            self.move_to(0.75);
            assert!(self.seeks.is_empty(), "held, not let go");
            assert!(self.shows(150.0), "the bar shows where it is held");
        }

        /// The bar shows about this many seconds (the thumb's travel is a little
        /// shorter than the rail).
        fn shows(&self, seconds: f64) -> bool {
            (self.shown_s - seconds).abs() < 8.0
        }
    }

    /// The song goes where the thumb is let go, once, and the thumb is free again.
    #[test]
    fn the_song_goes_where_the_thumb_is_let_go() {
        let mut bar = Bar::new(song(1, 20.0));
        assert_eq!(bar.shown_s, 20.0);
        bar.press(0.25);
        assert!(bar.seeks.is_empty());
        assert!(bar.shows(50.0), "shown: {}", bar.shown_s);
        bar.move_to(0.75);
        assert!(bar.seeks.is_empty());
        assert!(bar.shows(150.0), "shown: {}", bar.shown_s);
        bar.release(0.75);
        assert_eq!(bar.seeks.len(), 1);
        assert!((bar.seeks[0] - 150.0).abs() < 8.0, "{:?}", bar.seeks);
        assert_eq!(bar.drag, None);
        bar.pass(Vec::new());
        assert_eq!(bar.shown_s, 20.0, "where the player says the song is");
        // The song plays on: the bar follows it and sends it nowhere.
        for live_s in [20.25, 61.337, 199.999] {
            bar.song = song(1, live_s);
            bar.pass(Vec::new());
            assert_eq!(bar.shown_s, live_s);
        }
        assert_eq!(bar.seeks.len(), 1);
    }

    /// The far end of the bar tells the song's length, or what is left of it; a dash
    /// for a song whose length is not known, which has neither.
    #[test]
    fn the_far_end_tells_the_length_or_what_is_left_of_it() {
        assert_eq!(length_text(Some(200_000), 50.0, false), "3:20");
        assert_eq!(length_text(Some(200_000), 50.0, true), "-2:30");
        assert_eq!(length_text(Some(200_000), 250.0, true), "-0:00");
        assert_eq!(length_text(Some(0), 83.0, false), "—");
        assert_eq!(length_text(Some(0), 83.0, true), "—");
        // Nothing plays: from nought to nought, as ever.
        assert_eq!(length_text(None, 0.0, false), "0:00");
        assert_eq!(length_text(None, 0.0, true), "0:00");
    }

    /// A thumb is held in one song. When another song plays before it is let go (the
    /// song ended, Next on a remote), it is given up: the bar shows where the new song
    /// is, and letting go sends that song nowhere. The next press works as ever.
    #[test]
    fn a_thumb_held_while_the_song_changes_is_given_up() {
        let mut bar = Bar::new(song(1, 20.0));
        bar.hold();
        bar.song = song(2, 3.0);
        bar.pass(Vec::new());
        assert_eq!(bar.drag, None);
        bar.move_to(0.5);
        assert_eq!(bar.shown_s, 3.0, "the pointer holds nothing any more");
        bar.release(0.5);
        assert_eq!(bar.seeks, Vec::<f64>::new(), "the new song plays on");
        bar.pass(Vec::new());
        assert_eq!(bar.shown_s, 3.0);
        bar.press(0.5);
        bar.release(0.5);
        assert_eq!(bar.seeks.len(), 1, "a new press is of the new song");
        assert!((bar.seeks[0] - 100.0).abs() < 8.0, "{:?}", bar.seeks);
    }

    /// A thumb held when the bar can no longer be moved (nothing plays any more, or a
    /// song of unknown length does) is given up: the pointer sends nothing while it
    /// stays down nor when it is let go, and the thumb is not left where it was held.
    #[test]
    fn a_thumb_held_when_the_bar_can_no_longer_be_moved_is_given_up() {
        for gone in [
            None,
            Some(SeekSong {
                item: 2,
                duration_s: 0.0,
                live_s: 5.0,
            }),
        ] {
            let mut bar = Bar::new(song(1, 20.0));
            bar.hold();
            bar.song = gone;
            bar.pass(Vec::new());
            assert!(!bar.enabled);
            bar.move_to(0.6);
            bar.move_to(0.4);
            bar.release(0.4);
            assert_eq!(bar.seeks, Vec::<f64>::new(), "after {gone:?}");
            assert_eq!(bar.drag, None);
            // The song plays again (or the next one with a length does).
            bar.song = song(1, 20.0);
            bar.pass(Vec::new());
            assert_eq!(bar.shown_s, 20.0, "after {gone:?}");
            assert_eq!(bar.seeks, Vec::<f64>::new(), "after {gone:?}");
        }
    }

    /// Escape gives a held thumb up: the song plays on where it is, also when the
    /// pointer is let go afterwards.
    #[test]
    fn escape_gives_a_held_thumb_up() {
        let mut bar = Bar::new(song(1, 20.0));
        bar.hold();
        bar.pass(vec![key(Key::Escape)]);
        assert_eq!(bar.seeks, Vec::<f64>::new());
        assert_eq!(bar.drag, None);
        bar.move_to(0.5);
        assert_eq!(bar.shown_s, 20.0, "the pointer holds nothing any more");
        bar.release(0.5);
        assert_eq!(bar.seeks, Vec::<f64>::new());
        bar.press(0.5);
        bar.release(0.5);
        assert_eq!(bar.seeks.len(), 1, "the next press works as ever");
    }

    /// A thumb whose letting go the bar did not see (it was not drawn then: a phone's
    /// player put away) is not held when the bar is drawn again. Nor is one that the
    /// pointer still holds down then: a bar that is not drawn follows nothing.
    #[test]
    fn a_thumb_is_not_held_by_a_bar_that_was_not_drawn() {
        let mut bar = Bar::new(song(1, 20.0));
        bar.hold();
        let at = bar.at(0.75);
        bar.run(vec![button(at, false)], false, false);
        bar.run(Vec::new(), false, false);
        bar.pass(Vec::new());
        assert_eq!(bar.shown_s, 20.0, "let go unseen");
        assert_eq!(bar.drag, None);
        assert_eq!(bar.seeks, Vec::<f64>::new());

        let mut bar = Bar::new(song(1, 20.0));
        bar.hold();
        bar.run(Vec::new(), false, false);
        bar.pass(Vec::new());
        assert_eq!(bar.drag, None, "still down, the bar back");
        bar.move_to(0.5);
        assert_eq!(bar.shown_s, 20.0);
        bar.release(0.5);
        assert_eq!(bar.seeks, Vec::<f64>::new());
    }

    /// A touch the system took (the swipe to another app) did not choose a place: the
    /// song plays on where it is, on the bar of the window as on a phone's.
    #[test]
    fn a_touch_the_system_took_sends_the_song_nowhere() {
        let mut bar = Bar::new(song(1, 20.0));
        bar.hold();
        // As `touch` lets go of it: far from where it went down, then up, then gone.
        let at = bar.at(0.75);
        let let_go = vec![
            Event::PointerMoved(at + vec2(40.0, 40.0)),
            button(at, false),
            Event::PointerGone,
        ];
        bar.run(let_go, true, true);
        assert_eq!(bar.seeks, Vec::<f64>::new());
        assert_eq!(bar.drag, None);
        bar.pass(Vec::new());
        assert_eq!(bar.shown_s, 20.0);
    }

    /// A song whose length is not known (0) has no places to go to, and its bar
    /// cannot be moved; the time gone is shown all the same, and counts on.
    #[test]
    fn a_song_of_unknown_length_shows_the_time_gone() {
        let unknown = |live_s| {
            Some(SeekSong {
                item: 1,
                duration_s: 0.0,
                live_s,
            })
        };
        let mut bar = Bar::new(unknown(83.0));
        assert!(!bar.enabled);
        assert_eq!(bar.shown_s, 83.0);
        bar.press(0.25);
        bar.move_to(0.75);
        bar.release(0.75);
        assert_eq!(bar.seeks, Vec::<f64>::new(), "nowhere to go");
        bar.song = unknown(84.0);
        bar.pass(Vec::new());
        assert_eq!(bar.shown_s, 84.0);
        // A place that waits for the player is of a song with a length.
        let shown = SeekBar::begin(&mut None, unknown(84.0), Some(150.0), 1).shown_s;
        assert_eq!(shown, 84.0);
    }

    /// Where the song was sent is shown until the player is there, and never past
    /// the song's end.
    #[test]
    fn a_place_the_song_was_sent_to_is_shown_until_the_player_is_there() {
        let shown = |pending| SeekBar::begin(&mut None, song(1, 20.0), pending, 1).shown_s;
        assert_eq!(shown(Some(150.0)), 150.0);
        assert_eq!(shown(Some(LENGTH_S + 5.0)), LENGTH_S);
        assert_eq!(shown(None), 20.0);
    }

    /// The keyboard moves the song as before: an arrow on the bar that has the
    /// keyboard is one step, sent at once.
    #[test]
    fn an_arrow_key_on_the_bar_sends_the_song_a_step_on() {
        let mut bar = Bar::new(song(1, 20.0));
        bar.pass(vec![key(Key::Tab)]);
        bar.pass(Vec::new());
        bar.pass(vec![key(Key::ArrowRight)]);
        assert_eq!(bar.seeks.len(), 1);
        assert!(bar.seeks[0] > 20.0, "{:?}", bar.seeks);
        assert_eq!(bar.drag, None);
    }
}
