//! Adding a network folder (a share of a NAS over WebDAV): the form that asks where it
//! is and who to be there, the try that follows, and what the listener is told when
//! the try fails. The password typed here goes to the system's store for passwords
//! and into no other place (see `platform::secrets`).
use super::network::Why;
use super::{OneumApp, theme};
use crate::net::folders::{self, Folder};
use crate::net::tls;
use crate::platform::secrets::Secret;
use eframe::egui::{self, RichText};
use zeroize::Zeroize;

pub(super) enum Status {
    Editing,
    /// The server is being asked.
    Trying,
    Failed(Why),
}

/// What is typed into the form.
pub(super) struct FolderForm {
    pub address: String,
    pub name: String,
    pub user: String,
    pub password: String,
    focus: bool,
    pub status: Status,
    /// The id of the folder that is being tried for this form: what a try brings is
    /// this form's only when it is the try of that folder (a try that was left
    /// behind by a form since closed comes back to no one).
    trying: Option<String>,
}

/// The password field, by a name of its own: what egui keeps of a field (see where
/// the field is drawn) is found by it.
pub(super) const PASSWORD_FIELD: &str = "oneum-folder-password";

impl FolderForm {
    pub(super) fn new() -> Self {
        FolderForm {
            address: String::new(),
            name: String::new(),
            user: String::new(),
            password: String::new(),
            focus: true,
            status: Status::Editing,
            trying: None,
        }
    }
}

// The password does not stay in memory after the form is gone.
impl Drop for FolderForm {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// The address as it is asked for: with `https://` in front where no scheme was
/// typed, and ending with '/' (it names a folder). What a folder's name may hold and
/// an address may not is written as its escape: a space, and `#` and `?`, which in a
/// folder's address are letters of a name (it has no fragment and no query).
pub(super) fn folder_address(typed: &str) -> String {
    let typed = typed.trim();
    let address = if typed.contains("://") {
        typed.to_string()
    } else {
        format!("https://{typed}")
    };
    let path_at = address
        .find("://")
        .map(|at| at + 3)
        .and_then(|from| address[from..].find('/').map(|at| from + at))
        .unwrap_or(address.len());
    let (server, path) = address.split_at(path_at);
    let mut address = String::with_capacity(server.len() + path.len() + 8);
    address.push_str(server);
    for c in path.chars() {
        match c {
            ' ' => address.push_str("%20"),
            '#' => address.push_str("%23"),
            '?' => address.push_str("%3F"),
            c => address.push(c),
        }
    }
    if !address.ends_with('/') {
        address.push('/');
    }
    address
}

/// A field of the form: `hint` shows while it is empty and is what a screen reader
/// says the field is for, `name` is the field's own (see [`PASSWORD_FIELD`]).
fn form_field(
    ui: &mut egui::Ui,
    text: &mut String,
    hint: &str,
    name: &str,
    touch: bool,
    enabled: bool,
) -> egui::Response {
    let secret = name == PASSWORD_FIELD;
    let mut edit = egui::TextEdit::singleline(text)
        .hint_text(hint)
        .password(secret)
        .desired_width(f32::INFINITY)
        .id(egui::Id::unique(name));
    if touch {
        edit = edit
            .font(egui::FontId::proportional(17.0))
            .margin(egui::Margin::symmetric(10, 9));
    }
    let response = ui.add_enabled(enabled, edit);
    // The name is told with the kind of field it is: told as an ordinary one, the
    // password field would no longer be one a screen reader keeps to itself (the
    // UI library says so of the field, and what is said here replaces it).
    let role = if secret {
        egui::Role::PasswordInput
    } else {
        egui::Role::TextInput
    };
    response.widget_info(|| egui::WidgetInfo::labeled(role, true, hint));
    response
}

impl OneumApp {
    /// The folder the form describes, to be tried. `trusted`: the fingerprint of the
    /// server's certificate, when the listener has just said to trust it.
    pub(super) fn try_folder_form(&mut self, trusted: Option<String>) {
        let Some(form) = self.folder_form.as_mut() else {
            return;
        };
        let folder = Folder {
            id: folders::new_id(),
            name: form.name.clone(),
            url: folder_address(&form.address),
            user: form.user.trim().to_string(),
            pinned: trusted,
        }
        .sanitized();
        // (A folder that is on the list already is replaced, not added.)
        let full = self.settings.network_folders.len() >= folders::MAX_FOLDERS;
        match folder {
            Some(folder)
                if full
                    && !self
                        .settings
                        .network_folders
                        .iter()
                        .any(|known| known.url == folder.url) =>
            {
                form.status = Status::Failed(Why::Full);
            }
            Some(folder) => {
                form.status = Status::Trying;
                form.trying = Some(folder.id.clone());
                let password = Secret::new(form.password.as_str());
                self.network.try_folder(folder, password);
            }
            None => form.status = Status::Failed(Why::Address),
        }
    }

    /// The form, while it is open.
    pub(super) fn folder_form_window(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.folder_form.take() else {
            return;
        };
        let s = self.s();
        let touch = self.phone_mode;
        let modal = self.modal(ctx, egui::Id::unique("oneum-folder-form"));
        let width = 440.0_f32.min(ctx.content_rect().width() - 56.0);
        let (mut cancel, mut connect, mut trust) = (false, false, None::<String>);
        let trying = matches!(form.status, Status::Trying);
        // On a phone the form stands in the upper part of the screen and the keyboard
        // comes up over the lower. Where what is left between them is less than the
        // form is tall (a phone on its side), the form scrolls within it: its lower
        // fields and its buttons would lie under the keyboard, the password typed
        // without being seen.
        let room = if touch {
            // (What the dialog's own frame and a little air below it take is left
            // out; never less than one field.)
            let gap = super::dialogs::phone_dialog_gap(ctx);
            (super::dialogs::phone_dialog_room(ctx, gap) - 44.0).max(52.0)
        } else {
            f32::INFINITY
        };
        // (It scrolls only where it does not fit: as tall as it was the last time it
        // was laid out, which is known from the frame before. A scrolling part takes
        // the height it is given and no more, also once there is more again.)
        let height_id = egui::Id::unique("oneum-folder-form-height");
        let needed: f32 = ctx.data(|d| d.get_temp(height_id)).unwrap_or(0.0);
        let scrolls = needed > room;
        // The field that is typed into is brought into what is seen of a form that
        // scrolls: when it is chosen, and when the room changes (the keyboard comes
        // or goes, the phone is turned). Not while a finger is down: the field would
        // be moved from under it, and the finger's lifting would be a tap elsewhere,
        // which takes the field's attention away again.
        let reveal_id = egui::Id::unique("oneum-folder-form-reveal");
        let room_id = egui::Id::unique("oneum-folder-form-room");
        let room_before: f32 = ctx.data(|d| d.get_temp(room_id)).unwrap_or(room);
        ctx.data_mut(|d| d.insert_temp(room_id, room));
        if (room - room_before).abs() > 1.0 {
            ctx.data_mut(|d| d.insert_temp(reveal_id, true));
        }
        let shown = modal.show(ctx, |ui| {
            ui.set_width(width);
            let mut body = |ui: &mut egui::Ui| {
                ui.label(
                    RichText::new(s.folder_add_title)
                        .font(theme::semibold(if touch { 18.0 } else { 16.0 }))
                        .strong(),
                );
                ui.add_space(8.0);
                // (Each field under a name of its own: the form is laid out in one of
                // two ways, and a field that is typed into stays the same field when
                // the way changes, as it does when a phone is turned.)
                let field = |ui: &mut egui::Ui, text: &mut String, hint: &str, name: &str| {
                    let response = form_field(ui, text, hint, name, touch, !trying);
                    if response.gained_focus() {
                        ui.data_mut(|d| d.insert_temp(reveal_id, true));
                    }
                    if response.has_focus()
                        && !ui.input(|i| i.pointer.any_down())
                        && ui.data(|d| d.get_temp(reveal_id)).unwrap_or(false)
                    {
                        ui.data_mut(|d| d.insert_temp(reveal_id, false));
                        response.scroll_to_me(Some(egui::Align::Center));
                    }
                    ui.add_space(6.0);
                    response
                };
                let address = field(
                    ui,
                    &mut form.address,
                    s.folder_address_hint,
                    "oneum-folder-address",
                );
                if form.focus {
                    form.focus = false;
                    address.request_focus();
                }
                field(ui, &mut form.name, s.folder_name_hint, "oneum-folder-name");
                let user = field(ui, &mut form.user, s.folder_user_hint, "oneum-folder-user");
                let password = field(
                    ui,
                    &mut form.password,
                    s.folder_password_hint,
                    PASSWORD_FIELD,
                );
                // egui keeps what was typed into a field to take typing back: not of a
                // password (it would outlive the form, and come back with "undo").
                let field_id = egui::Id::unique(PASSWORD_FIELD);
                if let Some(mut state) = egui::text_edit::TextEditState::load(ui.ctx(), field_id) {
                    state.clear_undoer();
                    state.store(ui.ctx(), field_id);
                }
                // What the server said was said of what was typed then: of another
                // address, name or password nothing is known yet. (A certificate that
                // was shown is one server's: it is not to be trusted for another.)
                if (address.changed() || user.changed() || password.changed())
                    && matches!(form.status, Status::Failed(_))
                {
                    form.status = Status::Editing;
                }
                let dim = theme::dim(ui);
                ui.label(RichText::new(s.folder_password_note).small().color(dim));
                // A name and a password over a connection that is not encrypted.
                let plain = form
                    .address
                    .trim()
                    .get(..7)
                    .is_some_and(|start| start.eq_ignore_ascii_case("http://"));
                if plain && !form.user.trim().is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(s.folder_plain_warning)
                            .small()
                            .color(ui.visuals().warn_fg_color),
                    );
                }
                match &form.status {
                    Status::Editing => {}
                    Status::Trying => {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            super::widgets::working(ui, 18.0);
                            ui.label(RichText::new(s.folder_trying).color(dim));
                        });
                    }
                    Status::Failed(why) => {
                        ui.add_space(6.0);
                        let warn = ui.visuals().warn_fg_color;
                        match why {
                            Why::Untrusted(fingerprint) => {
                                ui.label(RichText::new(s.folder_untrusted).color(warn));
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(tls::spelled(fingerprint)).monospace().small(),
                                );
                                ui.add_space(4.0);
                                ui.label(RichText::new(s.folder_untrusted_how).small().color(dim));
                            }
                            Why::Refused => {
                                ui.label(RichText::new(s.folder_refused).color(warn));
                            }
                            Why::Address => {
                                ui.label(RichText::new(s.folder_bad_address).color(warn));
                            }
                            Why::Full => {
                                ui.label(RichText::new(s.folder_full).color(warn));
                            }
                            Why::NoPassword => {
                                ui.label(RichText::new(s.folder_no_password).color(warn));
                            }
                            Why::Moved => {
                                ui.label(RichText::new(s.folder_moved).color(warn));
                            }
                            Why::NotFound => {
                                ui.label(RichText::new(s.folder_not_found).color(warn));
                            }
                            Why::NotAFolder => {
                                ui.label(RichText::new(s.folder_not_webdav).color(warn));
                            }
                            Why::PlainPassword => {
                                ui.label(RichText::new(s.folder_plain_password).color(warn));
                            }
                            Why::NotTls => {
                                ui.label(RichText::new(s.folder_not_tls).color(warn));
                            }
                            Why::Other(reason) => {
                                ui.label(RichText::new(s.folder_unreachable).color(warn));
                                ui.label(RichText::new(reason).small().color(dim));
                            }
                        }
                    }
                }
                let can_connect = !trying && !form.address.trim().is_empty();
                if password.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && can_connect
                {
                    connect = true;
                }
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let dark = ui.visuals().dark_mode;
                    let ink = if dark {
                        egui::Color32::from_rgb(0x14, 0x14, 0x18)
                    } else {
                        egui::Color32::WHITE
                    };
                    let size = if touch {
                        egui::vec2((ui.available_width() - 8.0) / 2.0, 46.0)
                    } else {
                        egui::vec2(76.0, 28.0)
                    };
                    // The server showed a certificate nobody vouches for: the button that
                    // goes on says what going on means.
                    let untrusted = match &form.status {
                        Status::Failed(Why::Untrusted(fingerprint)) => Some(fingerprint.clone()),
                        _ => None,
                    };
                    let label = if untrusted.is_some() {
                        s.folder_trust
                    } else {
                        s.folder_connect
                    };
                    let go = egui::Button::new(RichText::new(label).strong().color(ink))
                        .fill(theme::accent(dark))
                        .min_size(size);
                    if ui.add_enabled(can_connect, go).clicked() {
                        match untrusted {
                            Some(fingerprint) => trust = Some(fingerprint),
                            None => connect = true,
                        }
                    }
                    if ui.add(egui::Button::new(s.cancel).min_size(size)).clicked() {
                        cancel = true;
                    }
                });
            };
            let height = if scrolls {
                ui.set_min_height(room);
                egui::ScrollArea::vertical()
                    .max_height(room)
                    .auto_shrink([false, false])
                    .show(ui, &mut body)
                    .content_size
                    .y
            } else {
                let top = ui.cursor().top();
                body(ui);
                ui.min_rect().bottom() - top
            };
            ui.ctx().data_mut(|d| d.insert_temp(height_id, height));
        });
        if cancel || shown.should_close() {
            // (A try that is under way comes back to no form, and is dropped.)
            return;
        }
        self.folder_form = Some(form);
        if let Some(fingerprint) = trust {
            self.try_folder_form(Some(fingerprint));
        } else if connect {
            self.try_folder_form(None);
        }
    }

    /// What a try of the form's folder brought: the folder is kept (its password in
    /// the system's store) and opened, or the form says why not.
    pub(super) fn take_tried_folder(&mut self) {
        let Some((folder, password, result)) = self.network.take_tried() else {
            return;
        };
        // The try of the form that is open, or of a script: one that was left behind
        // (its form was closed, or another address is being typed by now) is dropped
        // with its password.
        let of_the_form = self
            .folder_form
            .as_ref()
            .is_some_and(|form| form.trying.as_deref() == Some(folder.id.as_str()));
        if !of_the_form && !self.network.scripted_try {
            return;
        }
        self.network.scripted_try = false;
        let outcome = result.and_then(|()| {
            if folder.user.is_empty() {
                return Ok(());
            }
            folders::keep_password(&folder.id, &password).map_err(Why::Other)
        });
        match outcome {
            Ok(()) => {
                self.folder_form = None;
                // The same folder added again replaces what was there.
                let gone: Vec<String> = self
                    .settings
                    .network_folders
                    .iter()
                    .filter(|known| known.url == folder.url && known.id != folder.id)
                    .map(|known| known.id.clone())
                    .collect();
                for id in &gone {
                    self.forget_folder_password(id);
                }
                self.settings
                    .network_folders
                    .retain(|known| known.url != folder.url);
                self.settings.network_folders.push(folder.clone());
                folders::set_known(&self.settings.network_folders);
                self.network.open_network_folder(folder);
            }
            Err(why) => {
                self.network.last_try_failed = Some(why.clone());
                if let Some(form) = self.folder_form.as_mut() {
                    form.status = Status::Failed(why);
                }
            }
        }
    }

    /// Takes a network folder off the list and forgets its password.
    pub(super) fn forget_network_folder(&mut self, index: usize) {
        if index >= self.settings.network_folders.len() {
            return;
        }
        let folder = self.settings.network_folders.remove(index);
        self.forget_folder_password(&folder.id);
        folders::set_known(&self.settings.network_folders);
    }

    /// Forgets the password of a folder that is leaving the list. Where the system's
    /// store will not remove it, that is said (the folder is gone from the list, its
    /// password is not gone from the store), and the folder's id is kept to try
    /// again at the next start.
    fn forget_folder_password(&mut self, id: &str) {
        if folders::forget_password(id).is_ok() {
            return;
        }
        if !self
            .settings
            .passwords_to_forget
            .iter()
            .any(|left| left == id)
        {
            self.settings.passwords_to_forget.push(id.to_string());
        }
        self.warn_toast(self.s().network_password_kept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a screen reader is told of the form's fields: the password field is one
    /// for a password (what is typed into it is not read out as it is typed), the
    /// others are ordinary ones, each by what it is for.
    #[test]
    fn the_password_field_is_told_to_a_screen_reader_as_one() {
        use crate::ui::accessible::{Mirror, PASSWORD};
        use egui::accesskit::{Action, Role};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let (mut user, mut password) = (String::new(), String::from("open sesame"));
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            form_field(ui, &mut user, "Name", "oneum-folder-user", false, true);
            form_field(ui, &mut password, "Password", PASSWORD_FIELD, false, true);
        });
        // (The font texture is not drawn anywhere here.)
        output.textures_delta.clear();
        let update = output
            .platform_output
            .accesskit_update
            .take()
            .expect("an accessibility tree");
        let mut fields: Vec<(String, Role)> = update
            .nodes
            .iter()
            .filter(|(_, node)| node.supports_action(Action::SetValue))
            .map(|(_, node)| (node.label().unwrap_or_default().to_string(), node.role()))
            .collect();
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            fields,
            [
                ("Name".to_string(), Role::TextInput),
                ("Password".to_string(), Role::PasswordInput),
            ]
        );
        // The same as TalkBack is told it, and never the password itself.
        let mut mirror = Mirror::default();
        mirror.apply(&update);
        let flat = mirror.flatten();
        let told: Vec<(&str, bool)> = flat
            .nodes
            .iter()
            .filter(|node| !node.hint.is_empty())
            .map(|node| (node.hint.as_str(), node.flags & PASSWORD != 0))
            .collect();
        assert_eq!(told, [("Name", false), ("Password", true)]);
        assert!(flat.nodes.iter().all(|node| !node.text.contains("sesame")));
    }

    #[test]
    fn an_address_is_completed_as_a_folders() {
        for (typed, asked) in [
            ("nas.local:5006/music", "https://nas.local:5006/music/"),
            (" http://10.0.0.5/share/ ", "http://10.0.0.5/share/"),
            ("https://nas.local/a b", "https://nas.local/a%20b/"),
            ("HTTP://nas/music", "HTTP://nas/music/"),
        ] {
            assert_eq!(folder_address(typed), asked);
        }
        // (What is no address after that is refused where the folder is made.)
        let folder = |url: &str| Folder {
            id: "folder-1".into(),
            url: url.into(),
            ..Folder::default()
        };
        assert!(
            folder(&folder_address("nas.local/music"))
                .sanitized()
                .is_some()
        );
        // A name with a space, a `#` or a `?` in it is a name still.
        assert_eq!(
            folder_address("nas.local:5006/music/My Albums"),
            "https://nas.local:5006/music/My%20Albums/"
        );
        assert_eq!(
            folder_address("https://nas.local/C#/Who?"),
            "https://nas.local/C%23/Who%3F/"
        );
        assert!(
            folder(&folder_address("https://nas.local/a b"))
                .sanitized()
                .is_some_and(|folder| folder.url == "https://nas.local/a%20b/")
        );
        assert!(
            folder(&folder_address("https://nas local/a"))
                .sanitized()
                .is_none()
        );
        assert!(
            folder(&folder_address("smb://nas/music"))
                .sanitized()
                .is_none()
        );
    }
}
