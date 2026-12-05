//! The bottom bar: current track, transport controls, seek bar and volume.
//!
//! The bar is split into three zones with fixed proportions so the transport controls
//! stay where they are regardless of title length or window width.
use super::icons::Icon;
use super::{Nav, OneumApp, next_repeat, theme, widgets};
use crate::i18n::{Strings, format_time};
use crate::playback::{Command, ItemId, PlayState, RepeatMode};
use eframe::egui::{self, Align, Layout, RichText, Sense, Ui, UiBuilder};
use std::time::{Duration, Instant};

const ART_SIZE: f32 = 52.0;
/// The transport buttons (shuffle, previous, play, next, repeat) and the gap between
/// two of them: together they are a group of a fixed width.
const TRANSPORT_BUTTONS: [f32; 5] = [28.0, 30.0, 36.0, 30.0, 28.0];
const TRANSPORT_GAP: f32 = 10.0;
/// The buttons at both ends of the volume slider: to the mini player, and mute.
const MINI_BUTTON: f32 = 18.0;
const MUTE_BUTTON: f32 = 26.0;
/// How near the words beside the volume may come to the transport buttons.
const STATUS_GAP: f32 = 10.0;
/// The clock in front of the sleep timer's time.
const STATUS_CLOCK: f32 = 13.0;
/// The mark that stands for the words that have no room on the bar.
const STATUS_MORE: &str = "…";

/// How wide the transport buttons are together.
fn transport_width() -> f32 {
    TRANSPORT_BUTTONS.iter().sum::<f32>() + (TRANSPORT_BUTTONS.len() - 1) as f32 * TRANSPORT_GAP
}

/// How wide the volume slider is when `room` is left for it in its zone.
fn volume_slider_width(room: f32) -> f32 {
    (room - 44.0).clamp(60.0, 120.0)
}

/// The three zones of the bar (`full`: the room inside its margins).
#[derive(Debug, Clone, Copy)]
struct Zones {
    left: egui::Rect,
    centre: egui::Rect,
    right: egui::Rect,
}

impl Zones {
    fn of(full: egui::Rect) -> Self {
        let side = (full.width() * 0.27).clamp(170.0, 340.0);
        let left =
            egui::Rect::from_min_max(full.min, egui::pos2(full.left() + side, full.bottom()));
        let right = egui::Rect::from_min_max(egui::pos2(full.right() - side, full.top()), full.max);
        let centre = egui::Rect::from_min_max(
            egui::pos2(left.right() + 12.0, full.top()),
            egui::pos2(right.left() - 12.0, full.bottom()),
        );
        Self {
            left,
            centre,
            right,
        }
    }

    /// Where the transport buttons end: they stand in the middle of the centre zone,
    /// which is wider than they are, and what is in the right zone may use the room
    /// beside them.
    fn transport_right(&self) -> f32 {
        self.centre.center().x + transport_width() / 2.0
    }
}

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
                let zones = Zones::of(full);
                ui.allocate_rect(full, Sense::hover());
                let mut left_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(zones.left)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                self.now_playing(&mut left_ui);
                let mut centre_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(zones.centre)
                        .layout(Layout::top_down(Align::Center)),
                );
                self.transport(&mut centre_ui);
                let mut right_ui = ui.new_child(
                    UiBuilder::new()
                        .max_rect(zones.right)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                self.volume_controls(&mut right_ui, zones.transport_right() + STATUS_GAP);
            });
    }

    /// Cover, title and artist of the current track. Clicking the cover opens the album,
    /// clicking the title shows the track in the song list (each where the library has
    /// what it leads to).
    fn now_playing(&mut self, ui: &mut Ui) {
        let s = self.s();
        let track = self
            .player
            .current
            .and_then(|c| self.track(c.track_id))
            .cloned();
        let dim = theme::dim(ui);
        // The cover leads to the album where the library has it (a media server's
        // song is of an album it has not): only there is it something to press.
        let album_there = track
            .as_ref()
            .is_some_and(|track| super::panels::album_is_there(&self.snapshot, track));
        let sense = if album_there {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, art_response) = ui.allocate_exact_size(egui::Vec2::splat(ART_SIZE), sense);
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
        if album_there {
            // (A button to a screen reader, named for where it goes.)
            let named = format!("{}: {album}", s.go_to_album);
            art_response
                .widget_info(move || egui::WidgetInfo::labeled(egui::Role::Button, true, &named));
        }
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
            let listed = song_to_show(&self.snapshot, Some(track.id)).is_some();
            go_to_track = now_playing_title(ui, &track.title, listed);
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
        let [
            shuffle_size,
            previous_size,
            play_size,
            next_size,
            repeat_size,
        ] = TRANSPORT_BUTTONS;
        ui.allocate_ui_with_layout(
            egui::vec2(transport_width(), 36.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = TRANSPORT_GAP;
                let shuffle_label = if self.player.shuffle {
                    s.shuffle_on
                } else {
                    s.shuffle
                };
                if widgets::icon_button(
                    ui,
                    Icon::Shuffle,
                    &with_keys(shuffle_label, "⌘S"),
                    shuffle_size,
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
                    previous_size,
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
                let play = widgets::primary_icon_button(ui, icon, &hint, play_size);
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
                let next = with_keys(s.next_track, "⌘→");
                if widgets::icon_button(ui, Icon::Next, &next, next_size, false).clicked() {
                    player.send(Command::Next);
                }
                let (icon, label) = match self.player.repeat {
                    RepeatMode::Off => (Icon::Repeat, s.repeat_off),
                    RepeatMode::All => (Icon::Repeat, s.repeat_all),
                    RepeatMode::One => (Icon::RepeatOne, s.repeat_one),
                };
                let active = self.player.repeat != RepeatMode::Off;
                let repeat = with_keys(label, "⌘⇧R");
                if widgets::icon_button(ui, icon, &repeat, repeat_size, active).clicked() {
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
        // (It is that song's place: when another one has begun meanwhile, the thumb
        // of that one is not put there.)
        if let Some((item, target, since)) = self.seek_pending
            && (song.map(|song| song.item) != Some(item)
                || (live_s - target).abs() < 1.5
                || since.elapsed() > Duration::from_millis(1500))
        {
            self.seek_pending = None;
        }
        let pending = self.seek_pending.map(|(_, target, _)| target);
        SeekBar::begin(&mut self.seek_drag, song, pending, ctx.cumulative_pass_nr())
    }

    /// The slider of `bar`. The song is sent where the listener lets go of the thumb
    /// (or steps to with the keyboard).
    pub(super) fn seek_slider(&mut self, ui: &mut Ui, bar: &mut SeekBar) -> egui::Response {
        let name = self.s().seek_bar;
        let (response, seek_to) = bar.slider(ui, &mut self.seek_drag, self.touch_taken, name);
        if let Some(to) = seek_to {
            self.core.player.send(Command::SeekTo((to * 1000.0) as u64));
            self.seek_pending = self
                .player
                .current
                .map(|current| (current.item_id, to, Instant::now()));
        }
        response
    }

    /// The volume, the way to the mini player, and beside them what is on besides
    /// plain playing, in words that come no further left than `words_limit`.
    fn volume_controls(&mut self, ui: &mut Ui, words_limit: f32) {
        let s = self.s();
        let player = self.core.player.clone();
        // At the very right: the way to the mini player, and from it back.
        let mini = self.mini.is_some();
        let label = if mini { s.mini_leave } else { s.mini_enter };
        if widgets::icon_button(ui, Icon::Window, label, MINI_BUTTON, mini).clicked() {
            self.mini_toggle = true;
        }
        let mut volume = self.player.volume;
        ui.spacing_mut().slider_width = volume_slider_width(ui.available_width());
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
        if widgets::icon_button(ui, icon, &with_keys(label, "⌘⇧M"), MUTE_BUTTON, false).clicked()
        {
            self.toggle_mute();
        }
        let sleep_left = self
            .player
            .sleep_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        if sleep_left.is_some() {
            // The seconds count down without any input.
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        let words = status_words(
            s,
            sleep_left,
            self.section_words(),
            self.player.speed_percent,
            self.player.stop_after_current,
        );
        match status_line(ui, words_limit, &words) {
            None => {}
            Some(Status::Sleep) => player.send(Command::SetSleepTimer(None)),
            Some(Status::Section) => player.send(Command::ClearSection),
            Some(Status::Speed) => {
                self.settings.speed_percent = 100;
                player.send(Command::SetSpeed(100));
            }
            Some(Status::StopAfter) => player.send(Command::SetStopAfterCurrent(false)),
        }
    }
}

/// What the player bar tells beside the volume while it is on. A click switches it
/// off (the sleep timer, "stop after this song") or back (the speed, to the songs'
/// own; the section, to the whole song).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Sleep,
    Section,
    Speed,
    StopAfter,
}

struct StatusWord {
    status: Status,
    /// As it stands on the bar (the sleep timer's time has a clock in front of it).
    text: String,
    /// As it is named where it stands alone: in the menu of those without room.
    name: String,
    /// What it is and what a click on it does.
    hint: &'static str,
}

/// What is on besides plain playing, as the player bar tells it beside the volume,
/// from there leftwards: the sleep timer (`sleep_left`: the time it has left), the
/// section that is repeated (in words), another speed than the songs' own, and "stop
/// after this song".
fn status_words(
    s: &Strings,
    sleep_left: Option<Duration>,
    section: Option<String>,
    speed_percent: u16,
    stop_after: bool,
) -> Vec<StatusWord> {
    let mut words = Vec::new();
    if let Some(left) = sleep_left {
        let left = left.as_secs();
        let text = format!("{}:{:02}", left / 60, left % 60);
        words.push(StatusWord {
            status: Status::Sleep,
            name: format!("{} {text}", s.menu_sleep_timer),
            text,
            hint: s.sleep_cancel_hint,
        });
    }
    if let Some(text) = section {
        words.push(StatusWord {
            status: Status::Section,
            name: text.clone(),
            text,
            hint: s.section_cancel_hint,
        });
    }
    if speed_percent != 100 {
        let text = crate::i18n::Lang::speed_label(speed_percent);
        words.push(StatusWord {
            status: Status::Speed,
            name: format!("{} {text}", s.speed),
            text,
            hint: s.speed_cancel_hint,
        });
    }
    // (Said in words: a mark on the play button read as a drawing fault.)
    if stop_after {
        words.push(StatusWord {
            status: Status::StopAfter,
            name: s.stop_after_short.to_string(),
            text: s.stop_after_short.to_string(),
            hint: s.stop_after_cancel_hint,
        });
    }
    words
}

/// How many of the words (as wide as `widths` say, `gap` between two) have `room`,
/// and whether a mark of `mark` width stands for the rest: all of them when they
/// fit, else as many as fit beside the mark. Where not even the mark has room,
/// nothing is drawn.
fn words_with_room(widths: &[f32], gap: f32, mark: f32, room: f32) -> (usize, bool) {
    let all: f32 = widths.iter().sum::<f32>() + gap * widths.len().saturating_sub(1) as f32;
    if all <= room {
        return (widths.len(), false);
    }
    if mark > room {
        return (0, false);
    }
    // Each word that is told takes its width and the gap to what follows it (in
    // the end the mark).
    let mut told = 0;
    let mut used = mark;
    for width in widths {
        used += width + gap;
        if used > room {
            break;
        }
        told += 1;
    }
    (told, true)
}

/// How many of `words` are told on the bar when they are drawn from where `ui` stands
/// (its layout runs from right to left) and come no further left than `limit`, and
/// whether a mark stands for the rest.
fn status_room(ui: &Ui, limit: f32, words: &[StatusWord]) -> (usize, bool) {
    let font = egui::TextStyle::Small.resolve(ui.style());
    let gap = ui.spacing().item_spacing.x;
    let width = |text: &str| {
        let galley =
            ui.painter()
                .layout_no_wrap(text.to_string(), font.clone(), egui::Color32::WHITE);
        galley.size().x
    };
    let widths: Vec<f32> = words
        .iter()
        .map(|word| match word.status {
            Status::Sleep => width(&word.text) + gap + STATUS_CLOCK,
            _ => width(&word.text),
        })
        .collect();
    // (The next thing drawn ends where the room left before the layout wraps ends.)
    let room = ui.available_rect_before_wrap().right() - limit;
    words_with_room(&widths, gap, width(STATUS_MORE), room)
}

/// The words of what is on, drawn from where `ui` stands to the left (its layout
/// runs from right to left), each with what a click on it does as its hint. Returns
/// what was clicked.
///
/// The words stand beside the transport buttons and must not run over them (they
/// would cover them and take their clicks): none comes further left than `limit`.
/// Those that have no room there (in the mini player hardly any has) are told
/// together by one mark, whose hint names them and whose menu switches them off.
fn status_line(ui: &mut Ui, limit: f32, words: &[StatusWord]) -> Option<Status> {
    if words.is_empty() {
        return None;
    }
    let accent = theme::accent(ui.visuals().dark_mode);
    let (told, more) = status_room(ui, limit, words);
    let mut clicked = None;
    for word in &words[..told] {
        let text = RichText::new(&word.text).small().color(accent);
        let label = ui
            .add(egui::Label::new(text).sense(Sense::click()))
            .on_hover_text(word.hint);
        if word.status == Status::Sleep {
            // Right to left: the time first, then the clock in front of it.
            let (clock, _) =
                ui.allocate_exact_size(egui::Vec2::splat(STATUS_CLOCK), Sense::hover());
            super::icons::paint(ui.painter(), clock, Icon::Clock, accent);
        }
        if label.clicked() {
            clicked = Some(word.status);
        }
    }
    if more {
        let rest = &words[told..];
        let names: Vec<&str> = rest.iter().map(|word| word.name.as_str()).collect();
        let text = RichText::new(STATUS_MORE).small().color(accent);
        let mark = ui.add(egui::Label::new(text).sense(Sense::click()));
        // (A button to a screen reader, named for what it stands for.)
        let named = names.join(", ");
        mark.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &named));
        let mark = mark.on_hover_text(names.join("\n"));
        egui::Popup::menu(&mark).show(|ui| {
            let mut lines = |ui: &mut Ui| {
                for word in rest {
                    // Each is on: taking the tick away switches it off.
                    let mut on = true;
                    let line = ui.checkbox(&mut on, word.name.as_str());
                    if line.on_hover_text(word.hint).changed() {
                        clicked = Some(word.status);
                        ui.close();
                    }
                }
            };
            // One below the other where the window is high enough for that. The mini
            // player's is not (it is as high as the bar): there they stand side by
            // side, in as many rows as they need.
            let window = ui.ctx().content_rect();
            let line_height = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
            let margins = 16.0;
            if rest.len() as f32 * line_height + margins <= window.height() {
                lines(ui);
            } else {
                ui.set_max_width(window.width() - margins);
                ui.horizontal_wrapped(lines);
            }
        });
    }
    clicked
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

/// The song "Go to Current Song" shows among all songs: the one that plays, where
/// it has a row there. A song of a media server or of a network folder plays without
/// being in the library (and a song can be taken out of the library while it plays):
/// there is no row to show, and going there all the same opened the list on nothing,
/// with the search that was typed and the way back gone for it.
pub(super) fn song_to_show(
    snapshot: &crate::library::LibrarySnapshot,
    current: Option<crate::model::TrackId>,
) -> Option<crate::model::TrackId> {
    current.filter(|track| snapshot.get(*track).is_some())
}

/// The title of the song that plays, in the player bar. A click on it shows the song
/// among all songs, where it has a row there (`listed`: see [`song_to_show`]): true
/// when it was clicked then. The title of another song is text, with nothing to
/// press (as its cover is, which leads to no album).
fn now_playing_title(ui: &mut Ui, title: &str, listed: bool) -> bool {
    let text = RichText::new(title)
        .font(theme::semibold(13.5))
        .color(ui.visuals().strong_text_color());
    let label = egui::Label::new(text).truncate();
    if !listed {
        ui.add(label);
        return false;
    }
    ui.add(label.sense(Sense::click())).clicked()
}

/// A control's name with the keys that do the same, named as this system's keyboard
/// has them ("Next (⌘→)" on a Mac, "Next (Ctrl+→)" elsewhere).
fn with_keys(label: &str, keys: &str) -> String {
    format!("{label} ({})", crate::platform::key_names(keys))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;
    use eframe::egui::{Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect};
    use eframe::egui::{pos2, vec2};

    /// How long the songs of these tests are, in seconds.
    const LENGTH_S: f64 = 200.0;

    /// Whether a click on the title of the song that plays, drawn in the player bar,
    /// asks for the song to be shown, and whether the title is told to a screen
    /// reader as something that can be pressed.
    fn title_clicked(listed: bool) -> (bool, bool) {
        let ctx = Context::default();
        ctx.enable_accesskit();
        // (As the app's theme has it: text is not there to be marked with the pointer,
        // which would make every label something that takes a click.)
        ctx.all_styles_mut(|style| style.interaction.selectable_labels = false);
        let (mut at, mut clicked, mut pressable) = (Pos2::ZERO, false, false);
        for (pass, pressed) in [None, Some(true), Some(false)].into_iter().enumerate() {
            let events = match pressed {
                None => Vec::new(),
                Some(pressed) => vec![Event::PointerMoved(at), button(at, pressed)],
            };
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 100.0))),
                events,
                time: Some(pass as f64 * 0.05),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let from = ui.cursor().min;
                clicked |= now_playing_title(ui, "Song of a Server", listed);
                at = pos2(from.x + 10.0, (from.y + ui.cursor().top()) / 2.0);
            });
            // (The font texture is not drawn anywhere here.)
            output.textures_delta.clear();
            let update = output
                .platform_output
                .accesskit_update
                .take()
                .expect("an accessibility tree");
            pressable = update.nodes.iter().any(|(_, node)| {
                node.value() == Some("Song of a Server")
                    && node.supports_action(egui::accesskit::Action::Click)
            });
        }
        (clicked, pressable)
    }

    /// "Go to Current Song" shows the song that plays among all songs. A song of a
    /// media server has no row there (it plays without being in the library): asked
    /// for, the list opened with nothing shown in it, the search that was typed and
    /// the way back gone. For such a song there is nothing to go to: the command does
    /// nothing, and its title in the player bar is text, not something to press.
    #[test]
    fn a_song_that_is_not_among_all_songs_is_not_gone_to() {
        let snapshot =
            crate::library::LibrarySnapshot::from_tracks(vec![crate::model::test_track(3)]);
        assert_eq!(song_to_show(&snapshot, Some(3)), Some(3));
        assert!(crate::library::Library::is_remote(-3));
        assert_eq!(song_to_show(&snapshot, Some(-3)), None);
        // (Nor one that was taken out of the library while it plays.)
        assert_eq!(song_to_show(&snapshot, Some(4)), None);
        assert_eq!(song_to_show(&snapshot, None), None);

        assert_eq!(title_clicked(true), (true, true));
        assert_eq!(title_clicked(false), (false, false));
    }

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

    /// Everything the bar can tell beside the volume, on at once and at its longest.
    fn all_words(lang: Lang) -> Vec<StatusWord> {
        status_words(
            lang.strings(),
            Some(Duration::from_secs(90 * 60)),
            Some(lang.section_repeating("1:02:03", "1:02:33")),
            125,
            true,
        )
    }

    /// The names of the stand-ins for the transport buttons, in their order.
    const TRANSPORT_NAMES: [&str; 5] = ["shuffle", "previous", "play", "next", "repeat"];

    /// The player bar of a window: its zones as they are, the words beside the volume
    /// as they are, and stand-ins of the same sizes for the controls around them
    /// (the transport buttons, the seek row below them, the volume).
    struct Window {
        ctx: Context,
        time: f64,
        size: egui::Vec2,
        words: Vec<StatusWord>,
        /// Of the last pass: the left edge the words have to keep to.
        limit: f32,
        /// How many words were told on the bar, and whether the mark stood for more.
        told: (usize, bool),
        /// How far left the right zone's content came.
        left_most: f32,
        /// Where the stand-ins were, by name.
        places: Vec<(&'static str, Rect)>,
        /// The stand-ins that were clicked, and what the words switched off.
        pressed: Vec<&'static str>,
        switched_off: Vec<Status>,
        /// What a screen reader is told of the last pass: names and where they are.
        named: Vec<(String, Rect)>,
    }

    impl Window {
        /// A window `width` wide with these words on.
        fn new(width: f32, words: Vec<StatusWord>) -> Self {
            Self::of_size(vec2(width, 300.0), words)
        }

        /// The mini player: the bar is all there is.
        fn mini(words: Vec<StatusWord>) -> Self {
            Self::of_size(vec2(640.0, theme::PLAYER_BAR_HEIGHT), words)
        }

        fn of_size(size: egui::Vec2, words: Vec<StatusWord>) -> Self {
            let ctx = Context::default();
            theme::install(&ctx, false);
            ctx.enable_accesskit();
            let mut window = Self {
                ctx,
                time: 0.0,
                size,
                words,
                limit: 0.0,
                told: (0, false),
                left_most: 0.0,
                places: Vec::new(),
                pressed: Vec::new(),
                switched_off: Vec::new(),
                named: Vec::new(),
            };
            // (Twice: what is measured in the first pass is laid out in the second.)
            window.pass(Vec::new());
            window.pass(Vec::new());
            window
        }

        fn pass(&mut self, events: Vec<Event>) {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                events,
                time: Some(self.time),
                ..Default::default()
            };
            let Self {
                ctx,
                words,
                limit,
                told,
                left_most,
                places,
                pressed,
                switched_off,
                ..
            } = self;
            places.clear();
            let mut output = ctx.run_ui(input, |ui| {
                let frame = egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 8));
                egui::Panel::bottom("player-bar")
                    .frame(frame)
                    .exact_size(theme::PLAYER_BAR_HEIGHT)
                    .show(ui, |ui| {
                        let full = ui.available_rect_before_wrap();
                        let zones = Zones::of(full);
                        ui.allocate_rect(full, Sense::hover());
                        let mut stand_in = |ui: &mut Ui, name: &'static str, size: egui::Vec2| {
                            let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                            places.push((name, rect));
                            if response.clicked() {
                                pressed.push(name);
                            }
                        };
                        // As `transport` lays them out: the buttons, the seek row.
                        let mut centre_ui = ui.new_child(
                            UiBuilder::new()
                                .max_rect(zones.centre)
                                .layout(Layout::top_down(Align::Center)),
                        );
                        centre_ui.spacing_mut().item_spacing.y = 2.0;
                        centre_ui.allocate_ui_with_layout(
                            vec2(transport_width(), 36.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = TRANSPORT_GAP;
                                for (name, size) in
                                    TRANSPORT_NAMES.into_iter().zip(TRANSPORT_BUTTONS)
                                {
                                    stand_in(ui, name, egui::Vec2::splat(size));
                                }
                            },
                        );
                        let row = vec2(centre_ui.available_width(), 24.0);
                        stand_in(&mut centre_ui, "seek row", row);
                        // As `volume_controls` lays them out, from the right.
                        let mut right_ui = ui.new_child(
                            UiBuilder::new()
                                .max_rect(zones.right)
                                .layout(Layout::right_to_left(Align::Center)),
                        );
                        stand_in(&mut right_ui, "mini", egui::Vec2::splat(MINI_BUTTON));
                        right_ui.spacing_mut().slider_width =
                            volume_slider_width(right_ui.available_width());
                        let mut volume = 0.5;
                        right_ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false));
                        stand_in(&mut right_ui, "mute", egui::Vec2::splat(MUTE_BUTTON));
                        *limit = zones.transport_right() + STATUS_GAP;
                        *told = status_room(&right_ui, *limit, words);
                        switched_off.extend(status_line(&mut right_ui, *limit, words));
                        *left_most = right_ui.min_rect().left();
                    });
            });
            output.textures_delta.clear();
            self.named = output
                .platform_output
                .accesskit_update
                .iter()
                .flat_map(|update| &update.nodes)
                .filter_map(|(_, node)| {
                    let bounds = node.bounds()?;
                    let rect = Rect::from_min_max(
                        pos2(bounds.x0 as f32, bounds.y0 as f32),
                        pos2(bounds.x1 as f32, bounds.y1 as f32),
                    );
                    Some((node.label()?.to_string(), rect))
                })
                .collect();
        }

        fn place(&self, name: &str) -> Rect {
            let found = self.places.iter().find(|(place, _)| *place == name);
            found
                .map(|(_, rect)| *rect)
                .expect("a stand-in of that name")
        }

        /// A click: down in one pass, up in the next.
        fn click(&mut self, at: Pos2) {
            self.pass(vec![Event::PointerMoved(at), button(at, true)]);
            self.pass(vec![button(at, false)]);
            self.pass(Vec::new());
        }

        /// Where a screen reader is told something of this name is.
        fn named(&self, name: &str) -> Option<Rect> {
            let found = self.named.iter().find(|(label, _)| label == name);
            found.map(|(_, rect)| *rect)
        }
    }

    /// The words beside the volume (sleep timer, section, speed, "stops after song")
    /// never reach the transport buttons, whatever is on and however narrow the window
    /// is (the mini player's 640 points, the window's least width, and wider), in
    /// Korean and in English: every click on a transport button or on the seek row
    /// arrives there, and the words switch nothing off by it. What has no room is
    /// told by the mark, not left out; with room for all there is no mark.
    #[test]
    fn the_words_beside_the_volume_keep_clear_of_the_transport_buttons() {
        for lang in [Lang::Ko, Lang::En] {
            for width in [640.0, 760.0, 900.0, 1100.0, 1400.0, 1800.0] {
                let words = all_words(lang);
                let count = words.len();
                assert_eq!(count, 4);
                let mut window = Window::new(width, words);
                let case = format!("{lang:?} at {width}");
                let (told, more) = window.told;
                assert!(
                    window.left_most >= window.limit - 0.01,
                    "{case}: the words come to {} and may come to {}",
                    window.left_most,
                    window.limit
                );
                assert!(
                    window.limit >= window.place("repeat").right() + STATUS_GAP - 0.01,
                    "{case}: the limit is right of the buttons"
                );
                assert_eq!(more, told < count, "{case}: the rest is told by the mark");
                let seek = window.place("seek row");
                let mut probes: Vec<(&str, Pos2)> = Vec::new();
                for name in TRANSPORT_NAMES {
                    let rect = window.place(name);
                    probes.push((name, rect.center()));
                    probes.push((name, rect.right_center() - vec2(1.0, 0.0)));
                    probes.push((name, rect.right_top() + vec2(-1.0, 1.0)));
                    probes.push((name, rect.right_bottom() - vec2(1.0, 1.0)));
                }
                for back in [1.0, 20.0, 60.0, 120.0] {
                    probes.push(("seek row", seek.right_top() + vec2(-back, 1.0)));
                    probes.push(("seek row", seek.right_center() - vec2(back, 0.0)));
                }
                for (name, at) in probes {
                    window.pressed.clear();
                    window.click(at);
                    assert_eq!(window.pressed, [name], "{case}: a click at {at:?}");
                    assert_eq!(window.switched_off, [], "{case}: a click at {at:?}");
                    assert!(!egui::Popup::is_any_open(&window.ctx), "{case}: no menu");
                }
            }
            // Where the bar is at its narrowest hardly a word has room; a wide window
            // has room for all of them.
            assert!(Window::new(640.0, all_words(lang)).told.0 < 4, "{lang:?}");
            assert_eq!(Window::new(1800.0, all_words(lang)).told, (4, false));
        }
    }

    /// What has no room on the bar is not lost: the mark names it (for the pointer
    /// that rests on it and for a screen reader), and a click on the mark opens a
    /// menu in which each of them can be switched off, as a click on its words would.
    /// In the mini player too, whose window is no higher than the bar: every line of
    /// the menu is inside the window, also when the names are too long to stand in
    /// one row there (another font, another language).
    #[test]
    fn the_mark_tells_what_has_no_room_and_its_menu_switches_it_off() {
        let mut long = all_words(Lang::En);
        for (number, word) in long.iter_mut().enumerate() {
            word.name = format!("Something long to tell of it ({number})");
        }
        // Two of them only: the section that is repeated, and "stops after this song".
        let two = |lang: Lang| {
            let section = lang.section_repeating("1:02:03", "1:02:33");
            status_words(lang.strings(), None, Some(section), 100, true)
        };
        let cases = [
            ("Korean", all_words(Lang::Ko), false),
            ("Korean, mini player", all_words(Lang::Ko), true),
            ("English", all_words(Lang::En), false),
            ("English, mini player", all_words(Lang::En), true),
            ("long names, mini player", long, true),
            ("two, Korean, mini player", two(Lang::Ko), true),
            ("two, English, mini player", two(Lang::En), true),
        ];
        for (case, words, mini) in cases {
            let count = words.len();
            let names: Vec<String> = words.iter().map(|word| word.name.clone()).collect();
            let mut window = match mini {
                true => Window::mini(words),
                false => Window::new(640.0, words),
            };
            assert_eq!(window.told, (0, true), "{case}");
            let mark = window.named(&names.join(", "));
            let mark = mark.unwrap_or_else(|| panic!("{case}: the mark names them all"));
            window.click(mark.center());
            assert!(egui::Popup::is_any_open(&window.ctx), "{case}: the menu");
            assert_eq!(window.switched_off, [], "{case}");
            let screen = Rect::from_min_size(Pos2::ZERO, window.size);
            let mut rows: Vec<f32> = Vec::new();
            for name in &names {
                let line = window.named(name);
                let line = line.unwrap_or_else(|| panic!("{case}: a line for {name}"));
                assert!(
                    screen.contains_rect(line),
                    "{case}: the line {name} at {line:?} is in the window {screen:?}"
                );
                if !rows.contains(&line.top()) {
                    rows.push(line.top());
                }
            }
            // (How many stand in a row hangs on the font of the system the test runs
            // on: the long names never all four, the others perhaps. Two have room
            // one below the other even in the mini player.)
            match case {
                "long names, mini player" => assert!(rows.len() >= 2, "{case}: {rows:?}"),
                _ if mini && count > 2 => assert!(rows.len() <= 2, "{case}: {rows:?}"),
                _ => assert_eq!(rows.len(), count, "{case}: one below the other"),
            }
            // The last of them: "stops after this song".
            let line = window.named(&names[count - 1]).expect("its line");
            window.click(line.center());
            assert_eq!(window.switched_off, [Status::StopAfter], "{case}");
            assert!(!egui::Popup::is_any_open(&window.ctx), "{case}: put away");
        }
    }

    /// As many of the words are told as have room, in their order, and the mark
    /// stands for the rest; where not even the mark has room, nothing is drawn.
    #[test]
    fn as_many_words_are_told_as_have_room() {
        // (With the gaps between them: 264 wide. The mark: 10.)
        let widths = [30.0, 100.0, 30.0, 80.0];
        let told = |room| words_with_room(&widths, 8.0, 10.0, room);
        assert_eq!(told(264.0), (4, false));
        assert_eq!(told(263.9), (3, true));
        assert_eq!(told(194.0), (3, true));
        assert_eq!(told(193.9), (2, true));
        assert_eq!(told(156.0), (2, true));
        assert_eq!(told(155.9), (1, true));
        assert_eq!(told(48.0), (1, true));
        assert_eq!(told(47.9), (0, true));
        assert_eq!(told(10.0), (0, true));
        assert_eq!(told(9.9), (0, false));
        assert_eq!(told(-50.0), (0, false));
        assert_eq!(words_with_room(&[40.0], 8.0, 10.0, 40.0), (1, false));
        assert_eq!(words_with_room(&[40.0], 8.0, 10.0, 39.9), (0, true));
    }
}
