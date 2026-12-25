//! Small reusable widgets. Every icon-only control gets a tooltip and an accessibility name.
use super::icons::{self, Icon};
use super::theme;
use eframe::egui::{
    self, Align, Color32, Layout, Response, Role, Sense, Ui, UiBuilder, Vec2, WidgetInfo,
};

/// A mark that something is going on: an arc that goes round, drawn anew twelve
/// times a second. For work that may take long (a scan of the library): the UI
/// library's own spinner asks for the next frame at once, in every frame, and the
/// whole window is then laid out at the display's rate for as long as it shows.
pub fn working(ui: &mut Ui, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(80));
        let turn = (ui.input(|i| i.time) * 5.0) as f32;
        let radius = size * 0.5 - 2.0;
        let points: Vec<egui::Pos2> = (0..=18)
            .map(|step| {
                let angle = turn + step as f32 / 18.0 * std::f32::consts::PI * 1.5;
                rect.center() + radius * Vec2::new(angle.cos(), angle.sin())
            })
            .collect();
        let color = ui.visuals().strong_text_color().gamma_multiply(0.7);
        ui.painter()
            .add(egui::Shape::line(points, egui::Stroke::new(2.0, color)));
    }
    response
}

/// How the two buttons that end a window lie, and how large each is: side by side, on a
/// phone half as wide as the window and high enough for a finger. Where one of `labels`
/// does not fit into its half they lie one over the other: beside each other the wider
/// one pushed the other out of the window.
pub fn answers(ui: &Ui, touch: bool, labels: [&str; 2]) -> (Layout, Vec2) {
    let beside = Layout::right_to_left(Align::Center);
    if !touch {
        return (beside, Vec2::new(76.0, 28.0));
    }
    let font = egui::TextStyle::Button.resolve(ui.style());
    let wide = |label: &str| {
        let text = ui
            .painter()
            .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
        text.size().x + 2.0 * ui.spacing().button_padding.x
    };
    let half = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
    if labels.into_iter().any(|label| wide(label) > half) {
        let whole = Vec2::new(ui.available_width(), 46.0);
        return (Layout::top_down(Align::Center), whole);
    }
    (beside, Vec2::new(half, 46.0))
}

/// An icon-only button. `label` is used for the tooltip and for VoiceOver.
pub fn icon_button(ui: &mut Ui, icon: Icon, label: &str, size: f32, active: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let label_owned = label.to_string();
    response.widget_info(move || WidgetInfo::labeled(Role::Button, true, &label_owned));
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let dark = visuals.dark_mode;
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
        let color = if active {
            theme::accent(dark)
        } else if response.is_pointer_button_down_on() {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        icons::paint(ui.painter(), rect.shrink(size * 0.2), icon, color);
    }
    response.on_hover_text(label)
}

/// A filled circular button for the primary transport control.
pub fn primary_icon_button(ui: &mut Ui, icon: Icon, label: &str, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let label_owned = label.to_string();
    response.widget_info(move || WidgetInfo::labeled(Role::Button, true, &label_owned));
    if ui.is_rect_visible(rect) {
        let dark = ui.visuals().dark_mode;
        let mut fill = theme::accent(dark);
        if response.hovered() {
            fill = fill.gamma_multiply(0.88);
        }
        ui.painter().circle_filled(rect.center(), size / 2.0, fill);
        if response.has_focus() {
            ui.painter().circle_stroke(
                rect.center(),
                size / 2.0 + 2.0,
                ui.visuals().selection.stroke,
            );
        }
        let ink = if dark {
            Color32::from_rgb(0x14, 0x14, 0x18)
        } else {
            Color32::WHITE
        };
        icons::paint(ui.painter(), rect.shrink(size * 0.27), icon, ink);
    }
    response.on_hover_text(label)
}

/// Placeholder shown where a cover image would be.
pub fn art_placeholder(ui: &Ui, rect: egui::Rect, radius: f32) {
    let v = ui.visuals();
    ui.painter().rect_filled(rect, radius, v.faint_bg_color);
    ui.painter().rect_stroke(
        rect,
        radius,
        v.widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let side = rect.width().min(rect.height());
    icons::paint(
        ui.painter(),
        egui::Rect::from_center_size(rect.center(), Vec2::splat(side * 0.42)),
        Icon::Note,
        v.weak_text_color(),
    );
}

/// Paints a cover (or the placeholder) into `rect` so that it fills it: a picture of
/// another shape than the rect shows its middle, cut to the rect's shape, and is never
/// stretched. For a cover among others or beside text (a row, a cell of the grid, the
/// player bar), where every cover takes the same place.
pub fn art(ui: &Ui, rect: egui::Rect, cover: Option<super::art::Cover>, radius: f32) {
    match cover {
        Some(cover) => paint_cover(ui, rect, cover, cover.middle_for(rect.size()), radius),
        None => art_placeholder(ui, rect, radius),
    }
}

/// Paints a cover (or the placeholder) into `rect` whole: as large as fits, in the
/// middle. For the places where the cover itself is looked at, large and with nothing
/// beside it (Song Info, an album's page and the player on a phone): nothing of a
/// booklet's page or a photograph is cut off there.
pub fn art_whole(ui: &Ui, rect: egui::Rect, cover: Option<super::art::Cover>, radius: f32) {
    let all = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    match cover {
        Some(cover) => paint_cover(ui, cover.whole_in(rect), cover, all, radius),
        None => art_placeholder(ui, rect, radius),
    }
}

/// Paints the part `uv` of a cover's picture (0 to 1 each way) into `rect`.
fn paint_cover(ui: &Ui, rect: egui::Rect, cover: super::art::Cover, uv: egui::Rect, radius: f32) {
    egui::Image::new(egui::load::SizedTexture::new(cover.texture, rect.size()))
        .uv(uv)
        .corner_radius(radius)
        .paint_at(ui, rect);
}

/// Centered message for empty views.
pub fn empty_state(ui: &mut Ui, icon: Icon, title: &str, body: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.28).max(24.0));
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
        icons::paint(ui.painter(), rect, icon, ui.visuals().weak_text_color());
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(title)
                .font(theme::semibold(17.0))
                .strong(),
        );
        if !body.is_empty() {
            ui.label(egui::RichText::new(body).color(theme::dim(ui)));
        }
    });
}

/// A single-line label that truncates with an ellipsis (full text on hover).
pub fn truncated(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    ui.add(egui::Label::new(text).truncate())
}

// ----- settings building blocks ---------------------------------------------------------

/// A small heading above a group of settings.
pub fn section_title(ui: &mut Ui, text: &str) {
    let size = if theme::touch(ui.ctx()) { 13.5 } else { 12.0 };
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(text)
                .font(theme::semibold(size))
                .color(theme::dim(ui)),
        );
    });
    ui.add_space(4.0);
}

/// Explanatory text below a group of settings.
pub fn section_note(ui: &mut Ui, text: &str) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add_space(4.0);
        ui.add(egui::Label::new(egui::RichText::new(text).small().color(theme::dim(ui))).wrap());
    });
}

/// A rounded panel that groups related rows.
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let visuals = ui.visuals();
    let fill = if visuals.dark_mode {
        Color32::from_rgb(0x26, 0x26, 0x2C)
    } else {
        Color32::WHITE
    };
    let border = if visuals.dark_mode {
        Color32::from_rgb(0x36, 0x36, 0x3E)
    } else {
        Color32::from_rgb(0xDD, 0xDD, 0xE3)
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(14, 2))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            add_contents(ui)
        })
        .inner
}

/// A hairline between two rows of a [`card`].
pub fn row_divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    let color = divider_color(ui);
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        egui::Stroke::new(1.0, color),
    );
}

/// The colour of the thin lines between the rows of a card.
pub fn divider_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(0x34, 0x34, 0x3C)
    } else {
        Color32::from_rgb(0xE4, 0xE4, 0xEA)
    }
}

/// One setting: what it is on the left (title, optional explanation), its control on the
/// right. The control is laid out right to left, so add the right-most widget first.
pub fn setting_row(
    ui: &mut Ui,
    title: &str,
    description: Option<&str>,
    enabled: bool,
    add_control: impl FnOnce(&mut Ui),
) {
    if theme::touch(ui.ctx()) {
        return setting_row_touch(ui, title, description, enabled, add_control);
    }
    let height = if description.is_some() { 54.0 } else { 42.0 };
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::hover());
    let mut control_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    if !enabled {
        control_ui.disable();
    }
    add_control(&mut control_ui);
    let control_left = control_ui.min_rect().left().min(rect.right());

    // Text block, centred vertically as a whole and never running under the control.
    let title_height = 18.0;
    let desc_height = if description.is_some() { 16.0 } else { 0.0 };
    let block = title_height + desc_height;
    let text_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.center().y - block / 2.0),
        egui::pos2((control_left - 12.0).max(rect.left() + 60.0), rect.bottom()),
    );
    let mut text_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(text_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    text_ui.spacing_mut().item_spacing.y = 0.0;
    let title_color = if enabled {
        text_ui.visuals().text_color()
    } else {
        theme::dim(&text_ui)
    };
    text_ui.add(egui::Label::new(egui::RichText::new(title).color(title_color)).truncate());
    if let Some(description) = description {
        let dim = theme::dim(&text_ui);
        text_ui
            .add(egui::Label::new(egui::RichText::new(description).small().color(dim)).truncate());
    }
}

/// [`setting_row`] on a phone: larger text, the explanation in full (wrapped, not cut
/// off), and a control that would leave the text less than half the width goes below
/// the text instead of beside it.
fn setting_row_touch(
    ui: &mut Ui,
    title: &str,
    description: Option<&str>,
    enabled: bool,
    add_control: impl FnOnce(&mut Ui),
) {
    const MIN_HEIGHT: f32 = 54.0;
    const CONTROL_HEIGHT: f32 = 40.0;
    let width = ui.available_width();
    // How wide the control was when it was last drawn: it is laid out before the text
    // can be, and what it needs decides where the text goes.
    let id = ui.scope_id().with(("setting-row", title));
    let known: Option<f32> = ui.data(|data| data.get_temp(id));
    let below = known.is_some_and(|control| control > width * 0.5);
    let text_width = if below {
        width
    } else {
        (width - known.unwrap_or(60.0) - 14.0).max(80.0)
    };
    let title_color = if enabled {
        ui.visuals().strong_text_color()
    } else {
        theme::dim(ui)
    };
    let title_galley = ui.painter().layout(
        title.to_string(),
        egui::FontId::proportional(16.0),
        title_color,
        text_width,
    );
    let description_galley = description.filter(|d| !d.is_empty()).map(|description| {
        ui.painter().layout(
            description.to_string(),
            egui::FontId::proportional(13.0),
            theme::dim(ui),
            text_width,
        )
    });
    let text_height = title_galley.size().y
        + description_galley
            .as_ref()
            .map_or(0.0, |galley| galley.size().y + 3.0);
    let height = if below {
        text_height + 10.0 + CONTROL_HEIGHT + 20.0
    } else {
        (text_height + 20.0).max(MIN_HEIGHT)
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let text_top = if below {
        rect.top() + 10.0
    } else {
        rect.center().y - text_height / 2.0
    };
    let title_height = title_galley.size().y;
    ui.painter()
        .galley(egui::pos2(rect.left(), text_top), title_galley, title_color);
    if let Some(galley) = description_galley {
        ui.painter().galley(
            egui::pos2(rect.left(), text_top + title_height + 3.0),
            galley,
            theme::dim(ui),
        );
    }
    let control_rect = if below {
        egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.bottom() - 10.0 - CONTROL_HEIGHT),
            egui::pos2(rect.right(), rect.bottom() - 10.0),
        )
    } else {
        rect
    };
    let mut control_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(control_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    if !enabled {
        control_ui.disable();
    }
    add_control(&mut control_ui);
    let used = control_ui.min_rect().width().min(width);
    if known.is_none_or(|known| (known - used).abs() > 0.5) {
        ui.data_mut(|data| data.insert_temp(id, used));
        // Laid out for another width: once more with what is known now.
        ui.ctx().request_repaint();
    }
}

/// The line each of these widths is on when a line has room for `room`: one after
/// another, a new line where the next does not fit.
fn in_lines(widths: &[f32], room: f32) -> Vec<usize> {
    let (mut line, mut used) = (0, 0.0);
    widths
        .iter()
        .map(|width| {
            if used > 0.0 && used + width > room {
                (line, used) = (line + 1, 0.0);
            }
            used += width;
            line
        })
        .collect()
}

/// A row of mutually exclusive choices drawn as one control (like a macOS segmented
/// control). Returns true when the choice changed. Each segment is a radio button for
/// assistive technology and can be reached with Tab.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    id_salt: &str,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    let touch = theme::touch(ui.ctx());
    let (height, pad) = if touch { (38.0, 14.0) } else { (28.0, 13.0) };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut widths: Vec<f32> = options
        .iter()
        .map(|(_, label)| {
            let galley =
                ui.painter()
                    .layout_no_wrap((*label).to_string(), font.clone(), Color32::WHITE);
            (galley.size().x + pad * 2.0).max(48.0)
        })
        .collect();
    let mut total: f32 = widths.iter().sum::<f32>() + 4.0;
    // On a narrow screen the segments give up padding, all by the same share, rather
    // than run off the side. On a desk they go on in the next line: beside a panel in a
    // small window there can be room for half of them, and those that ended out of sight
    // could not be chosen.
    let room = ui.available_width();
    let mut lines = vec![0; widths.len()];
    if touch && total > room && room > 0.0 {
        let scale = (room - 4.0) / (total - 4.0);
        for width in &mut widths {
            *width *= scale;
        }
        total = room;
    } else if total > room && room > 0.0 {
        lines = in_lines(&widths, room - 4.0);
        let line = |n| (lines.iter().zip(&widths)).filter(move |(at, _)| **at == n);
        total = (0..=lines.last().copied().unwrap_or(0))
            .map(|n| line(n).map(|(_, width)| width).sum::<f32>())
            .fold(0.0, f32::max)
            + 4.0;
    }
    let line_count = lines.last().map_or(1, |last| last + 1);
    let whole = egui::vec2(total, (height - 4.0) * line_count as f32 + 4.0);
    let (rect, _) = ui.allocate_exact_size(whole, Sense::hover());
    let visuals = ui.visuals().clone();
    let dark = visuals.dark_mode;
    let track = if dark {
        Color32::from_rgb(0x1A, 0x1A, 0x1F)
    } else {
        Color32::from_rgb(0xE8, 0xE8, 0xEE)
    };
    ui.painter().rect_filled(rect, 8.0, track);
    let mut changed = false;
    let (mut x, mut line) = (rect.left() + 2.0, 0);
    for (index, ((value, label), width)) in options.iter().zip(&widths).enumerate() {
        if lines[index] != line {
            (x, line) = (rect.left() + 2.0, lines[index]);
        }
        let seg = egui::Rect::from_min_size(
            egui::pos2(x, rect.top() + 2.0 + (height - 4.0) * line as f32),
            egui::vec2(*width, height - 4.0),
        );
        x += width;
        let response = ui.interact(seg, ui.scope_id().with((id_salt, index)), Sense::click());
        let selected = *current == *value;
        let enabled = ui.is_enabled();
        response.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, selected, *label));
        if response.clicked() && !selected {
            *current = *value;
            changed = true;
        }
        if selected {
            let fill = if dark {
                Color32::from_rgb(0x4A, 0x48, 0x78)
            } else {
                Color32::WHITE
            };
            ui.painter().rect_filled(seg, 6.0, fill);
            if !dark {
                ui.painter().rect_stroke(
                    seg,
                    6.0,
                    egui::Stroke::new(1.0, Color32::from_rgb(0xCF, 0xCF, 0xD8)),
                    egui::StrokeKind::Inside,
                );
            }
        } else if response.hovered() && enabled {
            ui.painter()
                .rect_filled(seg, 6.0, visuals.widgets.hovered.weak_bg_fill);
        }
        if response.has_focus() {
            ui.painter()
                .rect_stroke(seg, 6.0, visuals.selection.stroke, egui::StrokeKind::Inside);
        }
        let color = if !enabled {
            visuals.weak_text_color()
        } else if selected {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        ui.painter().text(
            seg.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            font.clone(),
            color,
        );
    }
    changed
}

/// An on/off switch. `label` names it for assistive technology (the visible title is
/// drawn by the row it sits in).
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let size = if theme::touch(ui.ctx()) {
        egui::vec2(51.0, 31.0)
    } else {
        egui::vec2(38.0, 22.0)
    };
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let enabled = ui.is_enabled();
    let state = *on;
    response.widget_info(|| WidgetInfo::selected(Role::Switch, enabled, state, label));
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, *on);
        let visuals = ui.visuals();
        let dark = visuals.dark_mode;
        let off = if dark {
            Color32::from_rgb(0x4A, 0x4A, 0x52)
        } else {
            Color32::from_rgb(0xC9, 0xC9, 0xD1)
        };
        let on_color = theme::accent(dark);
        let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
        let mut fill = Color32::from_rgb(
            mix(off.r(), on_color.r()),
            mix(off.g(), on_color.g()),
            mix(off.b(), on_color.b()),
        );
        if !enabled {
            fill = fill.gamma_multiply(0.5);
        }
        let half = rect.height() / 2.0;
        ui.painter().rect_filled(rect, half, fill);
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                half + 2.0,
                visuals.selection.stroke,
                egui::StrokeKind::Outside,
            );
        }
        let knob_x = rect.left() + half + (rect.width() - rect.height()) * t;
        ui.painter().circle_filled(
            egui::pos2(knob_x, rect.center().y),
            half - 2.0,
            Color32::WHITE,
        );
    }
    response
}

/// A tab of the settings window: icon and label, highlighted when selected.
pub fn tab_button(ui: &mut Ui, selected: bool, icon: Icon, label: &str) -> Response {
    // Measured with the heavier face so the tab keeps its width when it becomes selected.
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_string(), theme::semibold(13.0), Color32::WHITE);
    let font = if selected {
        theme::semibold(13.0)
    } else {
        egui::FontId::proportional(13.0)
    };
    let size = egui::vec2(galley.size().x + 14.0 + 8.0 + 24.0, 32.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, label));
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let dark = visuals.dark_mode;
        if selected {
            ui.painter()
                .rect_filled(rect, 8.0, visuals.selection.bg_fill);
        } else if response.hovered() {
            ui.painter()
                .rect_filled(rect, 8.0, visuals.widgets.hovered.weak_bg_fill);
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect,
                8.0,
                visuals.selection.stroke,
                egui::StrokeKind::Inside,
            );
        }
        let (text, ink) = if selected {
            (visuals.strong_text_color(), theme::accent(dark))
        } else {
            (visuals.text_color(), visuals.weak_text_color())
        };
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 12.0 + 7.0, rect.center().y),
            Vec2::splat(14.0),
        );
        icons::paint(ui.painter(), icon_rect, icon, ink);
        ui.painter().text(
            egui::pos2(icon_rect.right() + 8.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            text,
        );
    }
    response
}

/// A keyboard shortcut drawn as key caps: "⇧ ⌘ R" becomes three caps. Groups separated
/// by three spaces ("↑ ↓   ⇧ ↑ ↓") are alternatives, drawn with a gap between them.
/// Expects a right-to-left layout (the caps end at the right edge).
pub fn key_caps(ui: &mut Ui, keys: &str) {
    let dark = ui.visuals().dark_mode;
    let (fill, border) = if dark {
        (
            Color32::from_rgb(0x36, 0x36, 0x3E),
            Color32::from_rgb(0x4A, 0x4A, 0x54),
        )
    } else {
        (
            Color32::from_rgb(0xF2, 0xF2, 0xF6),
            Color32::from_rgb(0xD0, 0xD0, 0xD8),
        )
    };
    let text = ui.visuals().text_color();
    let font = egui::FontId::proportional(12.0);
    ui.spacing_mut().item_spacing.x = 3.0;
    let groups: Vec<&str> = keys.split("   ").collect();
    for (g, group) in groups.iter().enumerate().rev() {
        for key in group.split(' ').filter(|k| !k.is_empty()).rev() {
            // The Mac's modifier symbols are spelled out on other keyboards.
            let key = crate::platform::key_names(key);
            let galley = ui
                .painter()
                .layout_no_wrap(key.into_owned(), font.clone(), text);
            let width = (galley.size().x + 12.0).max(22.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 22.0), Sense::hover());
            ui.painter().rect_filled(rect, 5.0, fill);
            ui.painter().rect_stroke(
                rect,
                5.0,
                egui::Stroke::new(1.0, border),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                egui::pos2(
                    rect.center().x - galley.size().x / 2.0,
                    rect.center().y - galley.size().y / 2.0,
                ),
                galley,
                text,
            );
        }
        if g > 0 {
            ui.add_space(8.0);
        }
    }
}

/// Five stars, `rating` of them filled. Where `label` is given they can be set: a
/// click on a star gives that many, and a click on the last one that is filled takes
/// the rating away. Without a pointer too: with the keyboard (the arrows one star
/// more or less, a digit that many, Return or Space one more, round to none) and
/// with a screen reader, to which it is a control whose value goes up and down
/// (and which, pressed, gives one star more). Returns the rating that was chosen.
/// (Drawn, not written: the fonts that come with the app have no star.)
pub fn stars(ui: &mut Ui, rating: u8, size: f32, label: Option<&str>) -> Option<u8> {
    const COUNT: u8 = 5;
    let gap = (size * 0.18).round();
    let width = f32::from(COUNT) * size + f32::from(COUNT - 1) * gap;
    let sense = if label.is_some() {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, size), sense);
    let mut chosen: Option<u8> = None;
    if let Some(label) = label {
        let label = format!("{label}: {rating}");
        response.widget_info(move || WidgetInfo::slider(true, f64::from(rating), &label));
        let id = response.id;
        ui.ctx().accesskit_node_builder(id, |node| {
            node.set_min_numeric_value(0.0);
            node.set_max_numeric_value(f64::from(COUNT));
            node.set_numeric_value_step(1.0);
            if rating < COUNT {
                node.add_action(egui::accesskit::Action::Increment);
            }
            if rating > 0 {
                node.add_action(egui::accesskit::Action::Decrement);
            }
        });
        // (Asked before the input is taken: it holds the context, and asking who has
        // the keyboard while it is held would wait for ever.)
        let focused = response.has_focus();
        if focused {
            // The arrow keys belong to the stars while they have the keyboard: they
            // would otherwise also take it on to the control that lies that way.
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
        }
        let step = ui.input_mut(|input| {
            use egui::accesskit::Action;
            let mut step = input.num_accesskit_action_requests(id, Action::Increment) as i32
                - input.num_accesskit_action_requests(id, Action::Decrement) as i32;
            if focused {
                for key in [egui::Key::ArrowRight, egui::Key::ArrowUp] {
                    step += input.count_and_consume_key(egui::Modifiers::NONE, key) as i32;
                }
                for key in [egui::Key::ArrowLeft, egui::Key::ArrowDown] {
                    step -= input.count_and_consume_key(egui::Modifiers::NONE, key) as i32;
                }
            }
            step
        });
        if step != 0 {
            chosen = Some((i32::from(rating) + step).clamp(0, i32::from(COUNT)) as u8);
        }
        if focused {
            let digits = [
                egui::Key::Num0,
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
            ];
            for (stars, key) in digits.into_iter().enumerate() {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key)) {
                    chosen = Some(stars as u8);
                }
            }
        }
    }
    if ui.is_rect_visible(rect) {
        let accent = theme::accent(ui.visuals().dark_mode);
        let empty = theme::dim(ui).gamma_multiply(0.7);
        for star in 0..COUNT {
            let center = egui::pos2(
                rect.left() + size / 2.0 + f32::from(star) * (size + gap),
                rect.center().y,
            );
            // Ten corners, from the top: a tip, then the notch beside it, and so on.
            let corners: Vec<egui::Pos2> = (0..10)
                .map(|corner| {
                    let angle = (-90.0 + 36.0 * corner as f32).to_radians();
                    let radius = if corner % 2 == 0 {
                        size / 2.0
                    } else {
                        size * 0.21
                    };
                    center + radius * egui::vec2(angle.cos(), angle.sin())
                })
                .collect();
            if star < rating {
                // (Filled in parts that have no notch: the middle, and each tip.)
                let notches: Vec<egui::Pos2> = corners.iter().skip(1).step_by(2).copied().collect();
                ui.painter().add(egui::Shape::convex_polygon(
                    notches,
                    accent,
                    egui::Stroke::NONE,
                ));
                for tip in (0..10).step_by(2) {
                    ui.painter().add(egui::Shape::convex_polygon(
                        vec![corners[(tip + 9) % 10], corners[tip], corners[tip + 1]],
                        accent,
                        egui::Stroke::NONE,
                    ));
                }
            } else {
                ui.painter().add(egui::Shape::closed_line(
                    corners,
                    egui::Stroke::new(1.0, empty),
                ));
            }
        }
    }
    if chosen.is_some() {
        return chosen.filter(|stars| *stars != rating);
    }
    if !response.clicked() {
        return None;
    }
    // A click made without a pointer (Return or Space, a screen reader pressing it):
    // one star more, and from five to none.
    let Some(at) = response
        .interact_pointer_pos()
        .filter(|at| at.x.is_finite())
    else {
        return Some(if rating >= COUNT { 0 } else { rating + 1 });
    };
    let chosen = (((at.x - rect.left()) / (size + gap)).floor() as i32).clamp(0, 4) as u8 + 1;
    Some(if chosen == rating { 0 } else { chosen })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Choices that do not fit beside one another go on in the next line, each of them
    /// somewhere; one that is wider than the line has a line of its own.
    #[test]
    fn choices_go_on_in_the_next_line_where_there_is_no_room() {
        assert_eq!(in_lines(&[50.0, 50.0, 50.0], 150.0), [0, 0, 0]);
        assert_eq!(in_lines(&[50.0, 50.0, 50.0], 149.0), [0, 0, 1]);
        assert_eq!(in_lines(&[50.0, 200.0, 50.0, 40.0], 100.0), [0, 1, 2, 2]);
        assert_eq!(in_lines(&[200.0], 100.0), [0]);
        assert!(in_lines(&[], 100.0).is_empty());
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Stars that can be given are a control of their own: Tab reaches them, and the
    /// arrows and the digits set them, without the window ever stopping to answer (they
    /// once asked who had the keyboard while holding the input, and Song Info froze).
    /// The arrows are theirs while they have the keyboard: with other controls on
    /// every side (as in Song Info), an arrow gives or takes a star and the keyboard
    /// stays with the stars for the next one.
    #[test]
    fn stars_are_set_from_the_keyboard() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut rating = 2u8;
        // Draws one pass and says whether the stars have the keyboard after it.
        let frame = |events: Vec<egui::Event>, rating: &mut u8| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut focused = false;
            let mut output = ctx.run_ui(input, |ui| {
                let _ = ui.button("above");
                ui.horizontal(|ui| {
                    let _ = ui.button("left");
                    let id = ui.next_auto_id();
                    if let Some(chosen) = stars(ui, *rating, 16.0, Some("Rating")) {
                        *rating = chosen;
                    }
                    focused = ui.memory(|memory| memory.has_focus(id));
                    let _ = ui.button("right");
                });
                let _ = ui.button("below");
            });
            output.textures_delta.clear();
            focused
        };
        frame(Vec::new(), &mut rating);
        // Tab goes by "above" and "left" to the stars.
        for _ in 0..3 {
            frame(vec![key(egui::Key::Tab)], &mut rating);
            frame(Vec::new(), &mut rating);
        }
        assert!(frame(Vec::new(), &mut rating), "Tab reaches them");
        assert_eq!(rating, 2, "Tab only reaches them");
        frame(vec![key(egui::Key::ArrowRight)], &mut rating);
        assert_eq!(rating, 3);
        // One arrow a pass, as they are pressed: each of them is the stars'.
        for (arrow, stars) in [
            (egui::Key::ArrowLeft, 2),
            (egui::Key::ArrowLeft, 1),
            (egui::Key::ArrowUp, 2),
            (egui::Key::ArrowDown, 1),
            (egui::Key::ArrowRight, 2),
        ] {
            frame(vec![key(arrow)], &mut rating);
            assert_eq!(rating, stars, "after {arrow:?}");
            assert!(
                frame(Vec::new(), &mut rating),
                "the keyboard stays with the stars after {arrow:?}"
            );
        }
        frame(
            vec![key(egui::Key::ArrowLeft), key(egui::Key::ArrowLeft)],
            &mut rating,
        );
        assert_eq!(rating, 0, "two in one pass are two stars");
        frame(vec![key(egui::Key::Num5)], &mut rating);
        assert_eq!(rating, 5);
        frame(vec![key(egui::Key::ArrowRight)], &mut rating);
        assert_eq!(rating, 5, "no more than five");
        frame(vec![key(egui::Key::Num0)], &mut rating);
        assert_eq!(rating, 0);
    }
}
