//! The network folders the listener has added (a share of a NAS, over WebDAV): which
//! name, which password and which trusted certificate go with an address.
//!
//! A folder is kept in the settings without its password. The password is in the
//! system's store for passwords (`platform::secrets`), under the folder's id, and is
//! read from there the first time something of the folder is asked for; in memory it
//! is held as a [`Secret`] (wiped when let go of, never printed).
//!
//! An address gets a folder's name and password only when it lies inside that folder:
//! on the same server (scheme, host and port) and under the folder's path. A song's
//! address carries neither; whoever plays it asks here.
//!
//! The settings are a file anything of the listener's can write to, and the system's
//! store is not. So what says which server a password is for is kept in the store,
//! beside the password ([`KeptFor`]): a settings file in which a folder's address or
//! its trusted certificate was changed gets the folder asked as nobody, not the
//! password sent to the server named there.
use super::http::{Access, Url};
use crate::platform::secrets::{self, Secret};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

/// The most network folders that are kept.
pub const MAX_FOLDERS: usize = 32;

/// A network folder, as the settings keep it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Folder {
    /// The app's own name for it (letters, digits and hyphens): what its password is
    /// kept under.
    pub id: String,
    /// What the listener calls it.
    pub name: String,
    /// Where it is: an `http://` or `https://` address of a folder, ending with '/'.
    /// Never with a name or a password in it.
    pub url: String,
    /// The name to be there as. Empty: the server asks nobody.
    pub user: String,
    /// The fingerprint of the server's certificate, when the listener said to trust
    /// one that no authority stands behind (see `net::tls`).
    pub pinned: Option<String>,
    // (Earlier versions kept here how the server asked who is there, `sign_in`, to
    // hold an `http://` server to it. The password itself is never given over such
    // a connection now, and a file that has it is read without it.)
}

impl Folder {
    /// The folder with what a settings file can hold but the app never writes taken
    /// out; `None` when it is no folder at all (an address that cannot be asked for,
    /// an id that names no password).
    pub fn sanitized(mut self) -> Option<Folder> {
        let url = Url::parse_web(&self.url).ok()?;
        self.url = url.to_string();
        if !self.url.split('?').next().unwrap_or("").ends_with('/') {
            return None;
        }
        let plain_id = !self.id.is_empty()
            && self.id.len() <= 64
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !plain_id {
            return None;
        }
        let tidy = |text: &str, max: usize| -> String {
            text.chars()
                .filter(|c| !c.is_control())
                .take(max)
                .collect::<String>()
                .trim()
                .to_string()
        };
        self.name = tidy(&self.name, 80);
        if self.name.is_empty() {
            self.name = url.host.clone();
        }
        self.user = tidy(&self.user, 128);
        self.pinned = self
            .pinned
            .map(|print| print.to_ascii_lowercase())
            .filter(|print| print.len() == 64 && print.bytes().all(|b| b.is_ascii_hexdigit()));
        Some(self)
    }

    /// Whether `url` lies in this folder.
    fn holds(&self, url: &Url) -> bool {
        let Ok(own) = Url::parse_web(&self.url) else {
            return false;
        };
        // (As places: a server may write the folder's own path in another way than
        // it was typed here, and the entries of its listing come as it writes them.)
        // A place with a step in it (`.`, `..`, written plainly or as `%2e`) is no
        // place in the folder: the server takes it to lead elsewhere.
        let place = url.place();
        own.origin() == url.origin()
            && place.starts_with(&own.place())
            && !place.split('/').any(|step| step == "." || step == "..")
    }
}

/// A new id for a folder: nothing is told by it (not the server, not the name).
pub fn new_id() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 12];
    if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
        for byte in &mut bytes {
            *byte = fastrand::u8(..);
        }
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("folder-{hex}")
}

/// What a kept password is for: the server, and the certificate that is trusted of
/// it. A password is given to no other server, and not to one that is trusted in
/// another way than when it was kept (a certificate the listener never looked at).
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptFor {
    /// "https://host:port", as `Url::server` writes it.
    server: String,
    /// The fingerprint of the certificate that is trusted as it is, when there is
    /// one (lower case).
    pinned: Option<String>,
}

impl KeptFor {
    /// What a password of `folder` is for. `None` when its address is none.
    fn of(folder: &Folder) -> Option<KeptFor> {
        let url = Url::parse_web(&folder.url).ok()?;
        Some(KeptFor {
            server: url.server(),
            pinned: folder
                .pinned
                .as_ref()
                .map(|print| print.to_ascii_lowercase()),
        })
    }
}

/// A folder's password, with what it is for.
#[derive(Clone)]
struct Kept {
    password: Secret,
    /// `None`: kept without it (by a version of the app that did not write it down,
    /// or just now by the folder's form, which keeps the password before the folder
    /// is on the list). It is tied to its folder's server the first time the folder
    /// asks for it ([`password_of`]).
    kept_for: Option<KeptFor>,
}

impl Kept {
    /// As the system's store holds it: three lines, the server, the trusted
    /// fingerprint (or nothing) and the password.
    fn written(password: &Secret, kept_for: &KeptFor) -> Secret {
        let pinned = kept_for.pinned.as_deref().unwrap_or("");
        let word = password.reveal();
        // (Of the right size at once: a text that grows leaves copies of what it
        // held behind, and this one holds the password.)
        let mut text = String::with_capacity(kept_for.server.len() + pinned.len() + word.len() + 2);
        text.push_str(&kept_for.server);
        text.push('\n');
        text.push_str(pinned);
        text.push('\n');
        text.push_str(word);
        Secret::new(text)
    }

    /// Reads what the system's store holds. An entry of an earlier version is the
    /// password and nothing else, and is told apart by not being three lines that
    /// begin with a server and a fingerprint: a password has no line break in it
    /// (the form's field is one line, and one with a line break could never be
    /// sent to a server).
    fn read(entry: &Secret) -> Kept {
        let mut lines = entry.reveal().splitn(3, '\n');
        if let (Some(server), Some(pinned), Some(password)) =
            (lines.next(), lines.next(), lines.next())
            && is_server(server)
            && (pinned.is_empty() || is_fingerprint(pinned))
        {
            return Kept {
                password: Secret::new(password),
                kept_for: Some(KeptFor {
                    server: server.to_string(),
                    pinned: (!pinned.is_empty()).then(|| pinned.to_string()),
                }),
            };
        }
        Kept {
            password: entry.clone(),
            kept_for: None,
        }
    }
}

/// Whether `text` is a server as [`KeptFor`] writes it.
fn is_server(text: &str) -> bool {
    Url::parse_web(text).is_ok_and(|url| url.path == "/" && url.server() == text)
}

/// Whether `text` is a certificate's fingerprint as [`KeptFor`] writes it.
fn is_fingerprint(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

static KNOWN: RwLock<Vec<Folder>> = RwLock::new(Vec::new());
/// Passwords kept or read from the system's store in this run, by folder id.
static PASSWORDS: Mutex<Option<HashMap<String, Kept>>> = Mutex::new(None);

fn passwords() -> std::sync::MutexGuard<'static, Option<HashMap<String, Kept>>> {
    PASSWORDS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Has `kept` at hand for the folder `id` for the rest of this run.
fn hold(id: &str, kept: Kept) {
    passwords()
        .get_or_insert_with(HashMap::new)
        .insert(id.to_string(), kept);
}

/// Tells this module the folders there are (at the start, and whenever they change).
/// What was held of a folder that is no longer among them is let go of.
pub fn set_known(folders: &[Folder]) {
    *KNOWN.write().unwrap_or_else(|p| p.into_inner()) = folders.to_vec();
    if let Some(held) = passwords().as_mut() {
        held.retain(|id, _| folders.iter().any(|folder| &folder.id == id));
    }
}

/// The folder an address lies in: the one with the longest path, should one folder
/// be inside another.
pub fn folder_of(url: &str) -> Option<Folder> {
    let url = Url::parse_web(url).ok()?;
    deepest(&KNOWN.read().unwrap_or_else(|p| p.into_inner()), &url).cloned()
}

/// Of `folders`, the one `url` lies in that is deepest: its path as a place (see
/// `Url::place`), not as it is written. A folder written with `%XX` is longer as text
/// than one inside it written with the letters themselves.
fn deepest<'a>(folders: &'a [Folder], url: &Url) -> Option<&'a Folder> {
    folders
        .iter()
        .filter(|folder| folder.holds(url))
        .max_by_key(|folder| {
            Url::parse_web(&folder.url).map_or(0, |own| own.place().trim_end_matches('/').len())
        })
}

/// Keeps a folder's password: in the system's store, and at hand for this run.
///
/// The folder's form keeps the password first and puts the folder on the list when
/// the store has taken it, so which server it is for is not known here: it is
/// written down beside the password the first time the folder asks for it
/// ([`password_of`]), which is when the form opens the folder it has just added.
pub fn keep_password(id: &str, password: &Secret) -> Result<(), String> {
    secrets::put(id, password)?;
    hold(
        id,
        Kept {
            password: password.clone(),
            kept_for: None,
        },
    );
    Ok(())
}

/// Forgets a folder's password, here and in the system's store. `Err` when the
/// system's store would not remove it: it is still kept there (see
/// [`forget_passwords_left`]).
pub fn forget_password(id: &str) -> Result<(), String> {
    if let Some(held) = passwords().as_mut() {
        held.remove(id);
    }
    secrets::remove(id).inspect_err(|error| {
        tracing::warn!("a network folder's password could not be removed: {error}");
    })
}

/// Tries again to remove the passwords that could not be removed when their folders
/// were taken off the list (`left`: the folders' ids, kept in the settings), and
/// leaves in `left` those the system's store still would not remove. A folder that
/// is on the list again under that id keeps its password.
pub fn forget_passwords_left(left: &mut Vec<String>) {
    let known: Vec<String> = KNOWN
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(|folder| folder.id.clone())
        .collect();
    left.retain(|id| !known.contains(id) && forget_password(id).is_err());
}

/// The password of `folder`, when one is kept for the server the folder is at.
///
/// One that was kept without a word of what it is for (see [`Kept`]) is the
/// folder's, as it always was, and is tied to the folder's server now: written back
/// to the system's store with it. From then on a change of the folder's address in
/// the settings no longer takes the password along. (Before that it cannot be told
/// whether the address is the one the password was typed for: nothing but the
/// settings says so.)
fn password_of(folder: &Folder) -> Option<Secret> {
    let asked_for = KeptFor::of(folder)?;
    // (The lock is not held while the system's store is asked: it may take its
    // time, with a question to the person at the device.)
    let at_hand = passwords()
        .as_ref()
        .and_then(|held| held.get(&folder.id))
        .cloned();
    let kept = match at_hand {
        Some(kept) => kept,
        None => {
            let Some(entry) = secrets::get(&folder.id) else {
                tracing::warn!(
                    "the password of a network folder is not handed out by the system's store"
                );
                return None;
            };
            let read = Kept::read(&entry);
            hold(&folder.id, read.clone());
            read
        }
    };
    match &kept.kept_for {
        Some(kept_for) if *kept_for == asked_for => Some(kept.password),
        Some(_) => {
            tracing::warn!(
                "the password of a network folder was kept for another server, or for \
                 another certificate of it, than its folder names now: not given"
            );
            None
        }
        None => {
            if let Err(error) = secrets::put(&folder.id, &Kept::written(&kept.password, &asked_for))
            {
                // (For this run it is tied all the same; the store is tried again
                // the next time the app reads it.)
                tracing::warn!(
                    "the server of a network folder's password could not be written down: {error}"
                );
            }
            hold(
                &folder.id,
                Kept {
                    password: kept.password.clone(),
                    kept_for: Some(asked_for),
                },
            );
            Some(kept.password)
        }
    }
}

/// What a request to an address is made with.
#[derive(Debug, Default)]
pub struct Credentials {
    user: String,
    password: Secret,
    pinned: Option<String>,
    /// The folder has a name to sign in with, and the system's store did not hand
    /// its password out, or holds it for another server than the folder is at: the
    /// request is made as nobody.
    lacks_password: bool,
    /// The listener is trying these now (a folder's form).
    fresh: bool,
}

impl Credentials {
    /// For a folder that is being tried before it is added (nothing is kept yet).
    pub fn of(user: &str, password: &Secret, pinned: Option<&str>) -> Self {
        Credentials {
            user: user.to_string(),
            password: password.clone(),
            pinned: pinned.map(str::to_string),
            lacks_password: false,
            fresh: true,
        }
    }

    /// Whether the request is made as nobody because the password of the folder's
    /// name could not be read (see [`credentials_for`]). A refusal then says nothing
    /// about the name and the password.
    pub fn lacks_password(&self) -> bool {
        self.lacks_password
    }

    pub fn access(&self) -> Access<'_> {
        Access {
            account: (!self.user.is_empty()).then(|| (self.user.as_str(), self.password.reveal())),
            pinned: self.pinned.as_deref(),
            fresh: self.fresh,
        }
    }
}

/// The name, password and trusted certificate for a request to `url`: those of the
/// folder it lies in, or none.
pub fn credentials_for(url: &str) -> Credentials {
    let Some(folder) = folder_of(url) else {
        return Credentials::default();
    };
    let password = match folder.user.is_empty() {
        true => Some(Secret::default()),
        false => password_of(&folder),
    };
    match password {
        Some(password) => Credentials {
            user: folder.user,
            password,
            pinned: folder.pinned,
            lacks_password: false,
            fresh: false,
        },
        // The system's store does not hand the password out (locked, or the person
        // said no), or the one it holds was kept for another server: the server is
        // asked as nobody. A name with a password that is not the right one would
        // count as a failed sign-in there, request after request, and a NAS shuts
        // out who fails too often.
        None => Credentials {
            user: String::new(),
            password: Secret::default(),
            pinned: folder.pinned,
            lacks_password: true,
            fresh: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, url: &str, user: &str) -> Folder {
        Folder {
            id: id.into(),
            name: "NAS".into(),
            url: url.into(),
            user: user.into(),
            pinned: None,
        }
    }

    /// A folder inside another goes first however the two are written: the outer
    /// one with every letter as `%XX` is longer as text, not as a place.
    #[test]
    fn the_folder_inside_goes_first_however_it_is_written() {
        let outer = folder(
            "folder-a",
            "https://nas.local/%EC%9D%8C%EC%95%85/",
            "parent",
        );
        let inner = folder("folder-b", "https://nas.local/음악/아이/", "child");
        assert!(outer.url.len() > inner.url.len());
        let folders = [outer, inner];
        let at = |url: &str| deepest(&folders, &Url::parse_web(url).unwrap()).map(|f| f.id.clone());
        assert_eq!(
            at("https://nas.local/%EC%9D%8C%EC%95%85/%EC%95%84%EC%9D%B4/a.flac").as_deref(),
            Some("folder-b")
        );
        assert_eq!(
            at("https://nas.local/음악/아이/a.flac").as_deref(),
            Some("folder-b")
        );
        assert_eq!(
            at("https://nas.local/음악/b.flac").as_deref(),
            Some("folder-a")
        );
        assert_eq!(at("https://nas.local/video/b.flac"), None);
    }

    /// The folders that are known are one list for the whole process, and so is
    /// what is at hand of their passwords: the tests that set them take turns.
    fn turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// As when the app is started anew: nothing is at hand, and what the system's
    /// store keeps is read from it.
    fn start_anew(folders: &[Folder]) {
        *passwords() = None;
        set_known(folders);
    }

    /// The name and password an address is asked with, and whether a password is
    /// missed.
    fn asked_as(url: &str) -> (Option<(String, String)>, bool) {
        let found = credentials_for(url);
        let account = found
            .access()
            .account
            .map(|(user, word)| (user.to_string(), word.to_string()));
        (account, found.lacks_password())
    }

    /// A password is kept for a server, not for whatever address the settings give
    /// its folder: a settings file in which the folder's address was changed (by
    /// hand, or by something that can write there but cannot read the system's
    /// store) does not send the password to that other server. Another host,
    /// another port or `http://` for `https://` is another server. The folder is
    /// asked as nobody there, and says that it lacks its password.
    #[test]
    fn a_password_is_given_only_to_the_server_it_was_kept_for() {
        let _turn = turn();
        let me_with = |word: &str| (Some(("me".to_string(), word.to_string())), false);
        let kept = folder("folder-tied", "https://nas.example:5006/music/", "me");
        start_anew(std::slice::from_ref(&kept));
        keep_password("folder-tied", &Secret::new("word")).unwrap();
        assert_eq!(
            asked_as("https://nas.example:5006/music/a.flac"),
            me_with("word")
        );
        for elsewhere in [
            "https://elsewhere.example:5006/music/",
            "https://nas.example/music/",
            "http://nas.example:5006/music/",
        ] {
            let moved = Folder {
                url: elsewhere.into(),
                ..kept.clone()
            };
            // In the run that kept it, and in one that reads it from the store.
            set_known(std::slice::from_ref(&moved));
            assert_eq!(
                asked_as(&format!("{elsewhere}a.flac")),
                (None, true),
                "{elsewhere}"
            );
            start_anew(std::slice::from_ref(&moved));
            assert_eq!(
                asked_as(&format!("{elsewhere}a.flac")),
                (None, true),
                "{elsewhere}"
            );
        }
        // Asked for elsewhere, it is still kept for its own server: another folder
        // of that server's is that server, whatever its path.
        let deeper = Folder {
            url: "https://nas.example:5006/music/live/".into(),
            ..kept.clone()
        };
        start_anew(std::slice::from_ref(&deeper));
        assert_eq!(
            asked_as("https://nas.example:5006/music/live/a.flac"),
            me_with("word")
        );
        forget_password("folder-tied").unwrap();
        set_known(&[]);
    }

    /// The certificate the listener trusted is part of what a password was kept
    /// for: a settings file that names another one for the folder (or one where
    /// there was none) would have the password sent to whoever shows that
    /// certificate on the way to the server. It is not given then, nor when the
    /// trust is taken out of the file; with the certificate it was kept for, it is.
    #[test]
    fn a_password_is_given_only_under_the_trust_it_was_kept_under() {
        let _turn = turn();
        let me = (Some(("me".to_string(), "word".to_string())), false);
        let url = "https://nas.example/music/a.flac";
        let with = |id: &str, pinned: Option<String>| Folder {
            pinned,
            ..folder(id, "https://nas.example/music/", "me")
        };
        let (shown, other) = ("ab".repeat(32), "cd".repeat(32));

        // Kept for a server with a certificate of its own, which was looked at.
        let trusted = with("folder-pin", Some(shown.clone()));
        start_anew(std::slice::from_ref(&trusted));
        keep_password("folder-pin", &Secret::new("word")).unwrap();
        assert_eq!(asked_as(url), me);
        for changed in [Some(other.clone()), None] {
            start_anew(&[with("folder-pin", changed)]);
            assert_eq!(asked_as(url), (None, true));
        }
        // (However the settings write the fingerprint.)
        start_anew(&[with("folder-pin", Some(shown.to_ascii_uppercase()))]);
        assert_eq!(asked_as(url), me);
        forget_password("folder-pin").unwrap();

        // Kept for a server an authority stands behind: no certificate is trusted
        // in its place afterwards.
        let usual = with("folder-ca", None);
        start_anew(std::slice::from_ref(&usual));
        keep_password("folder-ca", &Secret::new("word")).unwrap();
        assert_eq!(asked_as(url), me);
        start_anew(&[with("folder-ca", Some(other))]);
        assert_eq!(asked_as(url), (None, true));
        start_anew(std::slice::from_ref(&usual));
        assert_eq!(asked_as(url), me);
        forget_password("folder-ca").unwrap();
        set_known(&[]);
    }

    /// A password that an earlier version of the app kept is in the system's store
    /// as the password and nothing else. It goes on working for its folder, and the
    /// first time the folder asks for it, the folder's server (and the certificate
    /// trusted of it) is written down beside it: from then on it is a password like
    /// any other, and stays with that server.
    #[test]
    fn a_password_of_an_earlier_version_is_tied_to_its_folders_server_when_first_asked_for() {
        let _turn = turn();
        let me = |word: &str| (Some(("me".to_string(), word.to_string())), false);
        let shown = "0f".repeat(32);
        let plain = folder("folder-old-a", "https://nas.example:5006/music/", "me");
        let trusted = Folder {
            pinned: Some(shown.clone()),
            ..folder("folder-old-b", "https://10.0.0.5/share/", "me")
        };
        // (As the earlier version kept them.)
        secrets::put("folder-old-a", &Secret::new("old word 하나")).unwrap();
        secrets::put("folder-old-b", &Secret::new("p:a/s s")).unwrap();
        start_anew(&[plain.clone(), trusted.clone()]);
        // Nothing is read, and nothing is written, before a folder is asked for.
        assert_eq!(
            secrets::get("folder-old-a").unwrap().reveal(),
            "old word 하나"
        );
        assert_eq!(
            asked_as("https://nas.example:5006/music/a.flac"),
            me("old word 하나")
        );
        assert_eq!(asked_as("https://10.0.0.5/share/b.flac"), me("p:a/s s"));
        assert_eq!(
            secrets::get("folder-old-a").unwrap().reveal(),
            "https://nas.example:5006\n\nold word 하나"
        );
        assert_eq!(
            secrets::get("folder-old-b").unwrap().reveal(),
            format!("https://10.0.0.5\n{shown}\np:a/s s")
        );
        // The next run reads them as they are now, and gives them to their server…
        start_anew(&[plain.clone(), trusted]);
        assert_eq!(
            asked_as("https://nas.example:5006/music/a.flac"),
            me("old word 하나")
        );
        assert_eq!(asked_as("https://10.0.0.5/share/b.flac"), me("p:a/s s"));
        // …and to no other.
        let moved = Folder {
            url: "https://elsewhere.example:5006/music/".into(),
            ..plain
        };
        start_anew(&[moved]);
        assert_eq!(
            asked_as("https://elsewhere.example:5006/music/a.flac"),
            (None, true)
        );
        for id in ["folder-old-a", "folder-old-b"] {
            forget_password(id).unwrap();
            assert!(secrets::get(id).is_none());
        }
        set_known(&[]);
    }

    /// What the system's store holds is read back as it was written, whatever the
    /// password is made of, and what an earlier version kept (a password, on one
    /// line) is never taken for more than a password.
    #[test]
    fn what_is_kept_is_read_back_as_it_was_written() {
        let shown = "9a".repeat(32);
        for server in [
            "https://nas.example",
            "http://10.0.0.5:8080",
            "https://[fe80::1]:5006",
        ] {
            for pinned in [None, Some(shown.clone())] {
                for word in [
                    "word",
                    "",
                    " ",
                    "a\nb\n\nc",
                    "https://x.example",
                    "열려라 참깨 🔑",
                ] {
                    let kept_for = KeptFor {
                        server: server.to_string(),
                        pinned: pinned.clone(),
                    };
                    let read = Kept::read(&Kept::written(&Secret::new(word), &kept_for));
                    assert_eq!(read.password.reveal(), word, "{server} {word:?}");
                    assert_eq!(read.kept_for, Some(kept_for));
                }
            }
        }
        // (The server is written as `KeptFor::of` reads it from a folder.)
        let of = |url: &str| KeptFor::of(&folder("folder-1", url, "me")).map(|kept| kept.server);
        assert_eq!(
            of("HTTPS://NAS.example:443/Music/").as_deref(),
            Some("https://nas.example")
        );
        assert_eq!(
            of("http://10.0.0.5:8080/a/b/").as_deref(),
            Some("http://10.0.0.5:8080")
        );
        assert_eq!(of("not an address"), None);

        for old in [
            "word",
            "",
            "https://nas.example",
            "two\nlines",
            // Three lines that do not begin with a server and a fingerprint.
            "one\n\nthree",
            "https://nas.example/\n\nword",
            "https://nas.example/music\n\nword",
            "HTTPS://nas.example\n\nword",
            "ftp://nas.example\n\nword",
            "https://nas.example\nabc\nword",
            &format!("https://nas.example\n{}\nword", "9A".repeat(32)),
        ] {
            let read = Kept::read(&Secret::new(old));
            assert_eq!(read.password.reveal(), old, "{old:?}");
            assert_eq!(read.kept_for, None, "{old:?}");
        }
    }

    /// (With the tests that set the list of folders: see `turn`.)
    #[test]
    fn an_address_gets_the_account_of_the_folder_it_lies_in_and_no_other() {
        let _turn = turn();
        let music = folder("folder-a", "https://nas.local:5006/music/", "me");
        let inner = folder("folder-b", "https://nas.local:5006/music/kids/", "child");
        let open = folder("folder-c", "http://10.0.0.5/share/", "");
        set_known(&[music.clone(), inner.clone(), open]);
        keep_password("folder-a", &Secret::new("word a")).unwrap();
        keep_password("folder-b", &Secret::new("word b")).unwrap();

        let of = |url: &str| {
            let found = credentials_for(url);
            found
                .access()
                .account
                .map(|(user, word)| (user.to_string(), word.to_string()))
        };
        assert_eq!(
            of("https://nas.local:5006/music/a/b.flac"),
            Some(("me".into(), "word a".into()))
        );
        assert_eq!(
            of("https://nas.local:5006/music/kids/x.mp3"),
            Some(("child".into(), "word b".into())),
            "the folder inside goes first"
        );
        // Not inside: another path, port, scheme or host; a folder nobody is asked in.
        for url in [
            "https://nas.local:5006/video/a.flac",
            "https://nas.local:5006/musical/a.flac",
            "https://nas.local/music/a.flac",
            "http://nas.local:5006/music/a.flac",
            "https://nas.local.example:5006/music/a.flac",
            "http://10.0.0.5/share/a.flac",
            "not an address",
        ] {
            assert_eq!(of(url), None, "{url}");
        }
        assert_eq!(
            folder_of("https://nas.local:5006/music/x").unwrap().id,
            "folder-a"
        );

        // A folder that is gone takes what was held of it along; a password that is
        // forgotten is gone from the store as well.
        set_known(&[music]);
        assert_eq!(
            of("https://nas.local:5006/music/kids/x.mp3").unwrap().0,
            "me"
        );
        forget_password("folder-a").unwrap();
        // (Without its password the folder is asked as nobody.)
        assert_eq!(of("https://nas.local:5006/music/a.flac"), None);
        assert!(secrets::get("folder-a").is_none());
        secrets::remove("folder-b").unwrap();
        set_known(&[]);

        // A password the system's store will not remove: the folder's id is kept
        // and tried again, until the store removes it. An id that names a folder
        // of the list again is let go of with its password kept.
        for id in ["folder-x", "folder-y", "folder-z"] {
            secrets::put(id, &Secret::new("word")).unwrap();
        }
        secrets::refuse_removal("folder-x", true);
        assert!(forget_password("folder-x").is_err());
        let mut left = vec!["folder-x".to_string(), "folder-y".into(), "folder-z".into()];
        set_known(&[folder("folder-z", "https://nas.local/z/", "me")]);
        forget_passwords_left(&mut left);
        assert_eq!(left, ["folder-x"]);
        assert!(secrets::get("folder-x").is_some());
        assert!(secrets::get("folder-y").is_none());
        assert!(secrets::get("folder-z").is_some(), "a folder of the list");
        secrets::refuse_removal("folder-x", false);
        forget_passwords_left(&mut left);
        assert!(left.is_empty());
        assert!(secrets::get("folder-x").is_none());
        secrets::remove("folder-z").unwrap();
        set_known(&[]);

        // A folder whose password the system's store does not hand out is asked as
        // nobody: never with the name and a password that is not the right one.
        // (In this test, which owns the list of folders: the tests run side by side.)
        let locked = folder("folder-locked", "https://locked.example/share/", "me");
        let open = folder("folder-open-2", "https://open.example/share/", "");
        set_known(&[locked, open]);
        let found = credentials_for("https://locked.example/share/a.flac");
        assert!(found.access().account.is_none());
        assert!(found.lacks_password());
        // A folder without a name has no password to miss, nor has an address that
        // lies in no folder.
        assert!(!credentials_for("https://open.example/share/a.flac").lacks_password());
        assert!(!credentials_for("https://elsewhere.example/a.flac").lacks_password());
        keep_password("folder-locked", &Secret::new("word")).unwrap();
        let found = credentials_for("https://locked.example/share/a.flac");
        assert!(!found.lacks_password());
        assert_eq!(found.access().account, Some(("me", "word")));
        forget_password("folder-locked").unwrap();
    }

    /// A server writes the places in a folder its own way: the hex digits of an
    /// escape in lower case, an escape where none is needed, the folder's name in
    /// another case. They are in the folder all the same, and what only begins
    /// like it is not.
    #[test]
    fn a_place_written_another_way_is_still_in_its_folder() {
        let korean = folder(
            "folder-k",
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/",
            "me",
        );
        let url = |text: &str| Url::parse_web(text).unwrap();
        for inside in [
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/a.flac",
            "https://nas.example/%ec%9d%8c%ec%95%85/Live%20%282020%29/a.flac",
            "https://nas.example/음악/live%20(2020)/sub/b.flac",
            "https://NAS.example/%EC%9D%8C%EC%95%85/Live%20(2020)/",
        ] {
            assert!(korean.holds(&url(inside)), "{inside}");
        }
        for outside in [
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)2/a.flac",
            "https://nas.example/%EC%9D%8C%EC%95%85/a.flac",
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)%2Fa.flac",
            "http://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/a.flac",
            "https://nas.example:8443/%EC%9D%8C%EC%95%85/Live%20(2020)/a.flac",
            // (A step back up, written plainly or not, leads out of it.)
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/../../admin/x",
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/%2e%2e/%2E%2E/admin/x",
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/./../x",
        ] {
            assert!(!korean.holds(&url(outside)), "{outside}");
        }
        assert!(korean.holds(&url(
            "https://nas.example/%EC%9D%8C%EC%95%85/Live%20(2020)/..b/c.flac"
        )));
        assert_eq!(url("https://h/A%2fB/%ED%95%9C?x=%41").place(), "/a%2fb/한");
    }

    #[test]
    fn a_folder_of_a_settings_file_is_brought_into_shape_or_dropped() {
        let good = folder("folder-1", "HTTPS://NAS.local/Music/", " me ")
            .sanitized()
            .unwrap();
        assert_eq!(good.url, "https://nas.local/Music/");
        assert_eq!(good.user, "me");
        let mut pinned = folder("folder-1", "https://nas.local/m/", "");
        pinned.pinned = Some("AB".repeat(32));
        assert_eq!(pinned.sanitized().unwrap().pinned, Some("ab".repeat(32)));
        let mut bad_pin = folder("folder-1", "https://nas.local/m/", "");
        bad_pin.pinned = Some("xyz".into());
        assert_eq!(bad_pin.sanitized().unwrap().pinned, None);
        let mut unnamed = folder("folder-1", "http://10.0.0.5/share/", "");
        unnamed.name = " \u{7} ".into();
        assert_eq!(unnamed.sanitized().unwrap().name, "10.0.0.5");
        for (id, url) in [
            ("folder-1", "ftp://nas.local/music/"),
            ("folder-1", "https://nas.local/music"),
            ("folder-1", "https://user:word@nas.local/music/"),
            ("", "https://nas.local/music/"),
            ("../x", "https://nas.local/music/"),
        ] {
            assert_eq!(folder(id, url, "").sanitized(), None, "{id} {url}");
        }
        let (a, b) = (new_id(), new_id());
        assert!(a != b && a.starts_with("folder-") && a.len() == 31);
        assert!(folder(&a, "http://h/", "").sanitized().is_some());
    }
}
