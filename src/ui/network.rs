//! Media servers of the network (DLNA/UPnP) and network folders (a share of a NAS over
//! WebDAV): finding the servers, and looking through what the server or the folder
//! that is open holds. A folder is shown the way a server is: its folders, and the
//! music files in them by their names. Nothing here touches the network before the view is
//! opened or a server is asked for: the app stays offline until the listener goes
//! there.
//!
//! All talking to servers happens on threads of its own; their results come back over
//! a channel and are taken in [`Browser::poll`].
use super::icons::{self, Icon};
use super::{Action, OneumApp, theme, widgets};
use crate::app::settings::SavedServer;
use crate::i18n::Lang;
use crate::library::LibraryError;
use crate::library::remote::RemoteTrack;
use crate::model::TrackId;
use crate::net::folders::{self, Credentials, Folder};
use crate::net::{NetError, dav, ssdp, upnp};
use crate::platform::secrets::Secret;
use crate::playback::Command;
use eframe::egui::{self, Align2, RichText, Sense, Ui};
use std::collections::VecDeque;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// How long the network is listened to for servers' answers.
#[cfg(not(test))]
const SEARCH_WAIT: Duration = Duration::from_secs(3);
/// How long the devices that answered are given to describe themselves, all at once.
const DESCRIBE_WAIT: Duration = Duration::from_secs(6);
/// How long one address is given to answer.
const ADDRESS_WAIT: Duration = Duration::from_secs(2);
/// A server's folder is read page by page (see `upnp::browse_all`), and no further
/// than this many entries (a server's "all songs" can be very long). A folder that
/// holds more says so under its entries (see `Browser::note`), and so does a network
/// folder that holds more than `dav::MAX_ENTRIES`.
const MAX_ENTRIES: usize = 5000;

/// Why a network folder could not be read or added.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Why {
    /// The server does not take the name and the password.
    Refused,
    /// The server's certificate is not one that is trusted (its fingerprint).
    Untrusted(String),
    /// What was typed is no address of a folder.
    Address,
    /// The system's store does not hand out the folder's password right now.
    NoPassword,
    /// There are as many folders as are kept.
    Full,
    /// The server sends the address on to one that is not followed (to `https://`
    /// from `http://`, mostly).
    Moved,
    /// The server has nothing at that path.
    NotFound,
    /// What answers at the address is not a folder of a share (a web page, a file).
    NotAFolder,
    /// An `https://` address whose port does not speak TLS.
    NotTls,
    /// An `http://` address whose server wants the password itself, which is not
    /// sent over such a connection.
    PlainPassword,
    /// Anything else, in the words of what went wrong.
    Other(String),
}

pub(super) fn why_of(error: NetError) -> Why {
    match error {
        NetError::Status(401 | 403) => Why::Refused,
        NetError::Untrusted { fingerprint } => Why::Untrusted(fingerprint),
        // (What was typed has been read as an address by now: this is one the
        // server sent the request on to.)
        NetError::BadAddress | NetError::Status(301 | 302 | 303 | 307 | 308) => Why::Moved,
        NetError::Status(404 | 410) => Why::NotFound,
        NetError::Status(200 | 405 | 501) => Why::NotAFolder,
        NetError::BadResponse(what) if what == dav::NOT_A_LISTING => Why::NotAFolder,
        NetError::BadResponse(what) if what == crate::net::tls::NOT_TLS => Why::NotTls,
        NetError::PasswordInTheOpen => Why::PlainPassword,
        other => Why::Other(other.to_string()),
    }
}

/// Why a folder that is kept in the list could not be read, for the listener. (`pinned`:
/// its certificate is one the listener trusted.)
pub(super) fn words_for(
    why: Option<&Why>,
    pinned: bool,
    s: &'static crate::i18n::Strings,
) -> &'static str {
    match why {
        Some(Why::Refused) => s.folder_refused_later,
        Some(Why::Untrusted(_)) if pinned => s.folder_changed_certificate,
        Some(Why::Untrusted(_)) => s.folder_untrusted_later,
        Some(Why::NoPassword) => s.folder_no_password,
        Some(Why::NotFound) => s.folder_not_found,
        Some(Why::PlainPassword) => s.folder_plain_password_later,
        _ => s.network_failed,
    }
}

/// A network folder's listing as the view shows a server's: its folders, and of its
/// files those that are music by their names, each with its address.
fn folder_page(entries: Vec<dav::Entry>) -> upnp::Page {
    let entries: Vec<upnp::Entry> = entries
        .into_iter()
        .filter_map(|entry| {
            if entry.folder {
                return Some(upnp::Entry::Folder(upnp::Folder {
                    id: entry.url,
                    title: entry.name,
                    child_count: None,
                }));
            }
            // (A cover picture, a text file: not shown.) The kind of file is told
            // by its name: a folder gives none.
            let mime = upnp::type_of_name(&entry.name)?;
            let title = match entry.name.rsplit_once('.') {
                Some((stem, _)) if !stem.is_empty() => stem.to_string(),
                _ => entry.name.clone(),
            };
            Some(upnp::Entry::Item(upnp::Item {
                id: entry.url.clone(),
                title,
                artist: None,
                album: None,
                album_artist: None,
                genre: None,
                track_number: None,
                art_url: None,
                audio: true,
                resources: vec![upnp::Resource {
                    url: entry.url,
                    mime: mime.to_string(),
                    size: entry.size,
                    duration_ms: None,
                    sample_rate: None,
                    bit_depth: None,
                    channels: None,
                    converted: false,
                }],
            }))
        })
        .collect();
    let total = entries.len() as u32;
    upnp::Page {
        entries,
        total,
        returned: total,
        unread: false,
    }
}

enum Event {
    /// A network folder was read.
    FolderPage {
        ticket: u64,
        /// What it holds, and whether that is not all (see `dav::Listing::cut`).
        result: Result<(upnp::Page, bool), Why>,
    },
    /// A folder the listener wants to add was asked whether it is there.
    Tried {
        folder: Folder,
        password: Secret,
        result: Result<(), Why>,
    },
    Found(Vec<upnp::Server>),
    /// A saved server was asked for by its address.
    Opened {
        ticket: u64,
        result: Result<upnp::Server, String>,
    },
    Page {
        ticket: u64,
        result: Result<upnp::Page, String>,
        /// What follows the page: the next one, nothing, or more than is read.
        rest: upnp::Rest,
    },
    /// A media server was looked for at an address the listener gave.
    Added {
        /// The listing that was awaited when the address was given.
        ticket: u64,
        server: Option<upnp::Server>,
    },
}

/// What the view shows of the folder that is open, under the folder's bar.
#[derive(Debug, Clone, PartialEq)]
enum Shown {
    /// Why it could not be read, in its entries' place: nothing of it was read.
    Failure,
    /// It has no entries to show: these words in their place.
    Words(String),
    /// Its entries (those read so far, while it is being read), and in a line
    /// under them what is missing of the folder, where something is.
    Entries(Option<String>),
}

pub(super) struct Browser {
    ctx: egui::Context,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    /// Servers that answered when the network was asked, in this run.
    found: Vec<upnp::Server>,
    searching: bool,
    /// Whether the network was asked at all (it is, once, when the view is first shown).
    searched: bool,
    /// The server that is open.
    server: Option<upnp::Server>,
    /// The folders gone into, outermost first: id and title.
    path: Vec<(String, String)>,
    entries: Vec<upnp::Entry>,
    /// The tracks among `entries` that can be played, each with its place there.
    /// Worked out when the entries change (a long folder is not gone through in
    /// every frame), and handed out by its handle.
    playable: Arc<Vec<(usize, RemoteTrack)>>,
    loading: bool,
    /// The folder could not be read, or not to its end: what was read of it by
    /// then is in `entries` all the same.
    failed: bool,
    /// An entry of the open folder could not be read and was passed over (see
    /// `upnp::Page::unread`): the folder is not whole without it.
    unread: bool,
    /// The open folder holds more than is read of it: how many of its entries were
    /// read, and how many it holds where its server says so.
    not_read: Option<(u32, Option<u32>)>,
    /// Which listing is awaited. An answer to an earlier one is dropped, and the
    /// thread that reads a long folder stops when it sees another number here.
    ticket: Arc<AtomicU64>,
    /// How many addresses the listener gave are being asked, each on a thread of its
    /// own.
    adding: usize,
    add_failed: bool,
    /// Servers added by their addresses, for the app to keep in the settings.
    added: VecDeque<upnp::Server>,
    /// The network folder that is open (`server` then stands for it by its name).
    folder: Option<Folder>,
    /// Why the open folder could not be read.
    pub(super) why: Option<Why>,
    /// The folders that were tried, for the app to keep or to say why not: each
    /// try that ended, in the order they ended in. (Not the last one alone. A try
    /// the listener has left behind can end in the same frame as the one the form
    /// waits for; had it taken that one's place, the form would wait for ever.)
    tried: VecDeque<(Folder, Secret, Result<(), Why>)>,
    /// The try under way was asked for by a verification script (there is no form).
    pub(super) scripted_try: bool,
    /// Why the last try of a folder failed (for verification scripts).
    pub(super) last_try_failed: Option<Why>,
    /// How a try of the system's store for passwords went (for verification scripts).
    pub(super) secret_selftest: Option<Result<String, String>>,
}

impl Browser {
    pub(super) fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = channel();
        Browser {
            ctx,
            tx,
            rx,
            found: Vec::new(),
            searching: false,
            searched: false,
            server: None,
            path: Vec::new(),
            entries: Vec::new(),
            playable: Arc::default(),
            loading: false,
            failed: false,
            unread: false,
            not_read: None,
            ticket: Arc::new(AtomicU64::new(0)),
            adding: 0,
            add_failed: false,
            added: VecDeque::new(),
            folder: None,
            why: None,
            tried: VecDeque::new(),
            scripted_try: false,
            last_try_failed: None,
            secret_selftest: None,
        }
    }

    fn run(&self, name: &str, job: impl FnOnce(&Sender<Event>) + Send + 'static) -> bool {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                job(&tx);
                ctx.request_repaint();
            })
            .is_ok()
    }

    /// Takes what the threads have brought. Called every frame, also with the view
    /// not shown: a server added from a dialog must reach the settings.
    pub(super) fn poll(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Found(servers) => {
                    self.searching = false;
                    self.found = servers;
                }
                Event::Opened { ticket, result } => {
                    if ticket != self.ticket.load(Ordering::Acquire) {
                        continue;
                    }
                    match result {
                        Ok(server) => self.open(server),
                        Err(error) => {
                            tracing::info!(%error, "the server did not answer");
                            self.loading = false;
                            self.failed = true;
                        }
                    }
                }
                Event::Page {
                    ticket,
                    result,
                    rest,
                } => {
                    if ticket != self.ticket.load(Ordering::Acquire) {
                        continue;
                    }
                    self.loading = rest == upnp::Rest::Follows;
                    if let upnp::Rest::NotRead { read, of } = rest {
                        self.not_read = Some((read, of));
                    }
                    match result {
                        Ok(page) => {
                            self.unread |= page.unread;
                            if !page.entries.is_empty() {
                                self.entries.extend(page.entries);
                                self.note_entries();
                            }
                        }
                        // (The pages that came before this one stay: what was read
                        // of the folder is shown, and that it is not all of it.)
                        Err(error) => {
                            tracing::info!(%error, "could not read a folder of the server");
                            self.failed = true;
                        }
                    }
                }
                Event::FolderPage { ticket, result } => {
                    if ticket != self.ticket.load(Ordering::Acquire) {
                        continue;
                    }
                    self.loading = false;
                    match result {
                        Ok((page, cut)) => {
                            if cut && page.entries.is_empty() {
                                // (Thousands of files, and none of those that were
                                // read is music: there is no number to say.)
                                self.unread = true;
                            } else if cut {
                                self.not_read = Some((page.entries.len() as u32, None));
                            }
                            self.entries = page.entries;
                            self.note_entries();
                        }
                        Err(why) => {
                            // (Never the password: `Why` holds none.)
                            tracing::info!(?why, "could not read a network folder");
                            self.failed = true;
                            self.why = Some(why);
                        }
                    }
                }
                Event::Tried {
                    folder,
                    password,
                    result,
                } => self.tried.push_back((folder, password, result)),
                Event::Added { ticket, server } => {
                    self.adding = self.adding.saturating_sub(1);
                    let Some(server) = server else {
                        self.add_failed = true;
                        continue;
                    };
                    // The answer comes when it comes. It opens the server for a
                    // listener who is still where they gave the address; one who has
                    // opened something else by then goes on looking at that. The
                    // server is kept either way.
                    if ticket == self.ticket.load(Ordering::Acquire) {
                        self.open(server.clone());
                    }
                    self.added.push_back(server);
                }
            }
        }
    }

    /// A server added by its address that has not been handed out yet, to be kept.
    pub(super) fn take_added(&mut self) -> Option<upnp::Server> {
        self.added.pop_front()
    }

    /// Asks whether a folder the listener wants to add is there, as who they say.
    pub(super) fn try_folder(&mut self, folder: Folder, password: Secret) {
        self.last_try_failed = None;
        self.run("oneum-net-folder", move |tx| {
            let credentials = Credentials::of(&folder.user, &password, folder.pinned.as_deref());
            let mut folder = folder;
            let result = dav::listing(&folder.url, &credentials.access())
                .map(|listing| {
                    // The folder is kept by the address that gave the listing: the
                    // one that was typed, or the one its server sent the request on
                    // to (another address of the same server, and no folder that
                    // holds this one). What is in the folder lies under that one.
                    // A name the server only writes in its listing is not taken
                    // for the folder's address (see `dav::Listing::place`).
                    folder.url = listing.place;
                })
                .map_err(why_of);
            let _ = tx.send(Event::Tried {
                folder,
                password,
                result,
            });
        });
    }

    /// A folder that was tried and has not been handed out yet, with its password
    /// and how the try went.
    pub(super) fn take_tried(&mut self) -> Option<(Folder, Secret, Result<(), Why>)> {
        self.tried.pop_front()
    }

    /// Opens a network folder at its top.
    pub(super) fn open_network_folder(&mut self, folder: Folder) {
        self.server = Some(upnp::Server {
            name: folder.name.clone(),
            udn: format!("folder:{}", folder.id),
            location: folder.url.clone(),
            control_url: folder.url.clone(),
        });
        self.folder = Some(folder);
        self.path.clear();
        self.browse();
    }

    /// Whether what is open is a network folder (not a media server).
    pub(super) fn in_folder(&self) -> bool {
        self.folder.is_some()
    }

    /// The name and the address of the place that is open in a network folder.
    pub(super) fn open_place(&self) -> Option<(String, String)> {
        let folder = self.folder.as_ref()?;
        Some(match self.path.last() {
            Some((address, title)) => (title.clone(), address.clone()),
            None => (folder.name.clone(), folder.url.clone()),
        })
    }

    /// What is listed, and the number of the listing.
    pub(super) fn listed(&self) -> (u64, &[upnp::Entry]) {
        (self.ticket.load(Ordering::Acquire), &self.entries)
    }

    pub(super) fn is_loading(&self) -> bool {
        self.loading
    }

    /// Asks the network which media servers are there.
    pub(super) fn search(&mut self) {
        if self.searching {
            return;
        }
        self.searched = true;
        self.searching = self.run("oneum-net-search", |tx| {
            // Every device that answered is asked for its description at the same
            // time: one that is slow, or cannot be reached from here, does not hold
            // up the others, and the search as a whole ends when its time is over.
            let (done, described) = channel();
            // (A test asks nobody's network.)
            #[cfg(test)]
            let answers = super::monkey::servers();
            #[cfg(not(test))]
            let answers = ssdp::search(SEARCH_WAIT);
            for found in answers {
                let done = done.clone();
                let asked = std::thread::Builder::new()
                    .name("oneum-net-describe".into())
                    .spawn(move || {
                        let _ = done.send(upnp::describe_found(&found.location));
                    });
                if let Err(error) = asked {
                    tracing::debug!(%error, "a found device could not be asked");
                }
            }
            drop(done);
            let until = Instant::now() + DESCRIBE_WAIT;
            let mut servers: Vec<upnp::Server> = Vec::new();
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match described.recv_timeout(left) {
                    Ok(Ok(server)) if !servers.iter().any(|s| s.udn == server.udn) => {
                        servers.push(server);
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::debug!(%error, "not a media server after all"),
                    // All have answered, or the time is over.
                    Err(_) => break,
                }
            }
            servers.sort_by_key(|s| s.name.to_lowercase());
            let _ = tx.send(Event::Found(servers));
        });
    }

    /// Looks for a media server at what the listener typed: the address of a device
    /// description (`http://…`), or a host (name or number, with or without a port)
    /// that is then asked directly, without the network-wide question.
    ///
    /// An address given while another is still being asked is asked too, each on a
    /// thread of its own: none is dropped.
    pub(super) fn add_by_address(&mut self, text: &str) {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.add_failed = false;
        // What the listener looks at now: the answer opens the server only if that
        // is still so when it comes (see `poll`).
        let ticket = self.ticket.load(Ordering::Acquire);
        let asked = self.run("oneum-net-add", move |tx| {
            let _ = tx.send(Event::Added {
                ticket,
                server: server_at(&text),
            });
        });
        if asked {
            self.adding += 1;
        } else {
            // The address could not even be asked: said, not passed over.
            self.add_failed = true;
        }
    }

    fn next_ticket(&mut self) -> u64 {
        self.ticket.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Opens a server that was kept: it is asked again for where its lists are (the
    /// port can have changed since).
    pub(super) fn open_saved(&mut self, saved: &SavedServer) {
        self.folder = None;
        let ticket = self.next_ticket();
        self.server = Some(upnp::Server {
            name: saved.name.clone(),
            udn: String::new(),
            location: saved.location.clone(),
            control_url: String::new(),
        });
        self.path.clear();
        self.entries.clear();
        self.note_entries();
        self.failed = false;
        self.unread = false;
        self.not_read = None;
        let location = saved.location.clone();
        self.loading = self.run("oneum-net-open", move |tx| {
            let result = upnp::describe(&location).map_err(|e| e.to_string());
            let _ = tx.send(Event::Opened { ticket, result });
        });
    }

    pub(super) fn open(&mut self, server: upnp::Server) {
        self.folder = None;
        self.server = Some(server);
        self.path.clear();
        self.browse();
    }

    pub(super) fn open_folder(&mut self, id: &str, title: &str) {
        self.path.push((id.to_owned(), title.to_owned()));
        self.browse();
    }

    /// One folder up; out of the server from its top. False if no server was open.
    pub(super) fn up(&mut self) -> bool {
        if self.server.is_none() {
            return false;
        }
        if self.path.pop().is_some() {
            self.browse();
        } else {
            self.close();
        }
        true
    }

    pub(super) fn close(&mut self) {
        self.next_ticket();
        self.server = None;
        self.folder = None;
        self.why = None;
        self.path.clear();
        self.entries.clear();
        self.note_entries();
        self.loading = false;
        self.failed = false;
        self.unread = false;
        self.not_read = None;
    }

    /// Reads the folder that is open, from its start.
    pub(super) fn browse(&mut self) {
        let Some(server) = self.server.clone() else {
            return;
        };
        let ticket = self.next_ticket();
        self.entries.clear();
        self.note_entries();
        self.failed = false;
        self.unread = false;
        self.not_read = None;
        self.why = None;
        if let Some(folder) = &self.folder {
            // A network folder: one question gives all it holds. It is asked as the
            // folder's account (the address itself carries neither name nor password).
            let url = self
                .path
                .last()
                .map_or_else(|| folder.url.clone(), |(id, _)| id.clone());
            self.loading = self.run("oneum-net-folder", move |tx| {
                let credentials = folders::credentials_for(&url);
                let result = dav::listing(&url, &credentials.access())
                    .map(|listing| (folder_page(listing.entries), listing.cut))
                    .map_err(|error| match why_of(error) {
                        // Refused, and the name and password were not even given:
                        // the system's store did not hand the password out.
                        Why::Refused if credentials.lacks_password() => Why::NoPassword,
                        why => why,
                    });
                let _ = tx.send(Event::FolderPage { ticket, result });
            });
            return;
        }
        if server.control_url.is_empty() {
            // A kept server that has not answered yet: asked again.
            let saved = SavedServer {
                name: server.name,
                location: server.location,
            };
            self.open_saved(&saved);
            return;
        }
        let id = self
            .path
            .last()
            .map_or("0", |(id, _)| id.as_str())
            .to_owned();
        let current = Arc::clone(&self.ticket);
        self.loading = self.run("oneum-net-browse", move |tx| {
            upnp::browse_all(&server, &id, MAX_ENTRIES, |result, rest| {
                // (The listener has gone elsewhere: the rest is not asked for.)
                current.load(Ordering::Acquire) == ticket
                    && tx
                        .send(Event::Page {
                            ticket,
                            result: result.map_err(|e| e.to_string()),
                            rest,
                        })
                        .is_ok()
            });
        });
    }

    /// Where one is on the open server: the folder's name (the server's at its top),
    /// and the way to it ("server › folder"), empty at the top. `None` with no server
    /// open.
    pub(super) fn place(&self) -> Option<(String, String)> {
        let server = self.server.as_ref()?;
        let mut names = vec![server.name.as_str()];
        names.extend(self.path.iter().map(|(_, title)| title.as_str()));
        let here = names.pop().unwrap_or_default().to_owned();
        Some((here, names.join(" › ")))
    }

    /// What is said of the open folder when its entries are not all it holds: that
    /// some of it could not be read (an entry that was passed over, or a reading
    /// that failed after its first pages), and how far a folder was read that is
    /// longer than is read of one. `None` for a folder that is shown whole.
    fn note(&self, lang: Lang) -> Option<String> {
        let mut lines = Vec::new();
        if self.unread || (self.failed && !self.entries.is_empty()) {
            lines.push(lang.strings().network_partly_read.to_string());
        }
        if let Some((read, of)) = self.not_read {
            lines.push(lang.network_read_so_far(read as usize, of.map(|of| of as usize)));
        }
        (!lines.is_empty()).then(|| lines.join(" "))
    }

    /// What the view shows of the open folder. Entries that were read are shown,
    /// whatever became of the reading after them: a failure takes their place only
    /// when there are none (the buttons above them play and queue what `entries`
    /// holds, so what they act on is what is seen). A folder without entries is
    /// called empty unless something of it could not be read.
    fn shown(&self, lang: Lang) -> Shown {
        if self.entries.is_empty() && self.failed {
            Shown::Failure
        } else if self.entries.is_empty() && !self.loading {
            let empty = lang.strings().network_empty;
            Shown::Words(self.note(lang).unwrap_or_else(|| empty.to_string()))
        } else {
            Shown::Entries(self.note(lang))
        }
    }

    /// The tracks of the open folder that can be played, each with its place among
    /// the folder's entries.
    fn playable(&self) -> Arc<Vec<(usize, RemoteTrack)>> {
        Arc::clone(&self.playable)
    }

    /// To be called whenever `entries` has changed.
    fn note_entries(&mut self) {
        let server = self.server.as_ref().map_or("", |s| s.name.as_str());
        let playable = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                upnp::Entry::Item(item) => Some((index, remote_track(server, item)?)),
                upnp::Entry::Folder(_) => None,
            })
            .collect();
        self.playable = Arc::new(playable);
    }
}

/// The media server at an address the listener gave (see [`Browser::add_by_address`]).
fn server_at(text: &str) -> Option<upnp::Server> {
    if text
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
    {
        return upnp::describe(text).ok();
    }
    // A host: asked on the port every UPnP device listens on for such questions.
    let host = text
        .rsplit_once(':')
        .filter(|(_, port)| port.parse::<u16>().is_ok())
        .map_or(text, |(host, _)| host);
    let address = (host, 1900u16)
        .to_socket_addrs()
        .ok()?
        .find(|a| a.is_ipv4())?;
    ssdp::search_at(address, ADDRESS_WAIT)
        .iter()
        .find_map(|found| upnp::describe(&found.location).ok())
}

/// The file's kind as the app names kinds, from what the server calls it.
fn container_of(mime: &str, url: &str) -> &'static str {
    const KINDS: [&str; 12] = [
        "flac", "wav", "aiff", "m4a", "mp3", "ogg", "opus", "wv", "ape", "dsf", "dff", "mka",
    ];
    let by_mime = match mime {
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/aiff" | "audio/x-aiff" => "aiff",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/ogg" | "audio/x-ogg" | "application/ogg" => "ogg",
        "audio/opus" | "audio/x-opus" => "opus",
        "audio/x-wavpack" | "audio/wavpack" => "wv",
        "audio/x-ape" | "audio/ape" | "audio/x-monkeys-audio" => "ape",
        "audio/x-dsf" | "audio/dsf" => "dsf",
        "audio/x-dff" | "audio/dff" | "audio/x-dsd" | "audio/dsd" => "dff",
        "audio/x-matroska" | "audio/matroska" | "audio/webm" => "mka",
        _ => "",
    };
    if !by_mime.is_empty() {
        return by_mime;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let extension = path.rsplit_once('.').map_or("", |(_, e)| e).to_lowercase();
    let extension = match extension.as_str() {
        "aif" => "aiff",
        "mp4" => "m4a",
        "oga" => "ogg",
        "webm" => "mka",
        other => other,
    };
    KINDS
        .iter()
        .find(|k| **k == extension)
        .copied()
        .unwrap_or("")
}

/// A server's item as a track to queue; `None` for what cannot be played (a picture, a
/// video, a format the player does not read).
fn remote_track(server: &str, item: &upnp::Item) -> Option<RemoteTrack> {
    if !item.audio {
        return None;
    }
    let resource = upnp::best_resource(item)?;
    let artist = item.artist.clone().unwrap_or_default();
    Some(RemoteTrack {
        url: resource.url.clone(),
        server: server.to_owned(),
        title: item.title.clone(),
        album_artist: item.album_artist.clone().unwrap_or_else(|| artist.clone()),
        artist,
        album: item.album.clone().unwrap_or_default(),
        track_no: item.track_number,
        genre: item.genre.clone().unwrap_or_default(),
        duration_ms: resource.duration_ms.unwrap_or(0),
        container: container_of(&resource.mime, &resource.url).to_owned(),
        sample_rate: resource.sample_rate.unwrap_or(0),
        channels: resource.channels.unwrap_or(2),
        bit_depth: resource.bit_depth,
        file_size: resource.size.unwrap_or(0),
        art_url: item.art_url.clone(),
    })
}

/// The room around the line under a folder's entries (see `Browser::note`).
const NOTE_MARGIN: f32 = 8.0;

/// A list of `rows` rows that fills the room the view has left, each `row_height`
/// high and made by `add_rows` when it is in sight, and under the list `note`, in a
/// line that is in sight however far the list is scrolled. Without a note the list
/// has all the room.
///
/// Returns where the list is, and where the note is when there is one.
fn rows_with_note(
    ui: &mut Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    row_height: f32,
    rows: usize,
    note: Option<String>,
    add_rows: impl FnOnce(&mut Ui, std::ops::Range<usize>),
) -> (egui::Rect, Option<egui::Rect>) {
    let room = ui.available_rect_before_wrap();
    // (As wide as the room lets it be: on a phone the line takes two rows or three.)
    let note = note.map(|words| {
        let small = egui::TextStyle::Small.resolve(ui.style());
        let width = (room.width() - 2.0 * NOTE_MARGIN).max(0.0);
        ui.painter().layout(words, small, theme::dim(ui), width)
    });
    let mut list = egui::ScrollArea::vertical()
        .id_salt(salt)
        .auto_shrink(false);
    if let Some(note) = &note {
        // (The list leaves the line its room at the foot of the view.)
        let below = note.size().y + 2.0 * NOTE_MARGIN;
        list = list.max_height((room.height() - below).max(row_height));
    }
    let list = list.show_rows(ui, row_height, rows, add_rows).inner_rect;
    let note = note.map(|note| {
        // At the foot of the room, by the room's own measure: the line is in sight
        // whatever the spacing between the widgets is.
        let foot = egui::Rect::from_min_max(
            egui::pos2(
                room.left() + NOTE_MARGIN,
                room.bottom() - note.size().y - NOTE_MARGIN,
            ),
            room.right_bottom(),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(foot), |ui| ui.label(note))
            .inner
            .rect
    });
    (list, note)
}

/// One line of the view: an icon, a title with a second line under it, and something
/// short at the right.
fn row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    detail: &str,
    trailing: &str,
    faint: bool,
) -> egui::Response {
    let touch = theme::touch(ui.ctx());
    let height = if touch { 56.0 } else { 34.0 };
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let visuals = ui.visuals();
    if response.hovered() || response.has_focus() || response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, 6.0, visuals.widgets.hovered.weak_bg_fill);
    }
    let weak = visuals.weak_text_color();
    let ink = if faint { weak } else { visuals.text_color() };
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 20.0, rect.center().y),
        egui::Vec2::splat(if touch { 20.0 } else { 16.0 }),
    );
    icons::paint(ui.painter(), icon_rect, icon, weak);
    let small = egui::TextStyle::Small.resolve(ui.style());
    let trailing_width = if trailing.is_empty() { 0.0 } else { 56.0 };
    let text_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 42.0, rect.top()),
        egui::pos2(rect.right() - 10.0 - trailing_width, rect.bottom()),
    );
    let clipped = ui.painter().with_clip_rect(text_rect);
    let body = egui::TextStyle::Body.resolve(ui.style());
    let title_galley = ui.painter().layout_no_wrap(title.to_owned(), body, ink);
    if detail.is_empty() {
        clipped.galley(
            egui::pos2(
                text_rect.left(),
                rect.center().y - title_galley.size().y / 2.0,
            ),
            title_galley,
            ink,
        );
    } else {
        let detail_galley = ui
            .painter()
            .layout_no_wrap(detail.to_owned(), small.clone(), weak);
        let both = title_galley.size().y + detail_galley.size().y;
        let top = rect.center().y - both / 2.0;
        let below = top + title_galley.size().y;
        clipped.galley(egui::pos2(text_rect.left(), top), title_galley, ink);
        clipped.galley(egui::pos2(text_rect.left(), below), detail_galley, weak);
    }
    if !trailing.is_empty() {
        ui.painter().text(
            egui::pos2(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            trailing,
            small,
            weak,
        );
    }
    response
}

fn length(ms: u64) -> String {
    if ms == 0 {
        String::new()
    } else {
        crate::i18n::format_time(ms)
    }
}

/// What is done with tracks of a server once they are kept (see
/// `OneumApp::keep_and_hand_on`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandOn {
    /// The folder plays from the track at this place among those that were given.
    PlayFrom(usize),
    /// All of them play, from the first.
    PlayAll,
    PlayNext,
    Enqueue,
}

impl HandOn {
    /// The word for the player, given what `Library::add_remote` answered for the
    /// tracks (the id of each, `None` for one that could not be kept). Those that
    /// were kept go to the player, and a folder that plays from one song begins at
    /// that song, wherever it stands among those that were kept. `None` where there
    /// is nothing to do: none was kept, or the song to begin at was not.
    fn command(self, kept: &[Option<TrackId>]) -> Option<Command> {
        let tracks: Vec<TrackId> = kept.iter().flatten().copied().collect();
        if tracks.is_empty() {
            return None;
        }
        Some(match self {
            HandOn::PlayFrom(place) => {
                kept.get(place).copied().flatten()?;
                Command::PlayTracks {
                    tracks,
                    start_index: kept[..place].iter().flatten().count(),
                }
            }
            HandOn::PlayAll => Command::PlayTracks {
                tracks,
                start_index: 0,
            },
            HandOn::PlayNext => Command::PlayNext(tracks),
            HandOn::Enqueue => Command::Enqueue(tracks),
        })
    }
}

impl OneumApp {
    /// Every frame: what the network threads brought, and a server added by its
    /// address into the settings.
    pub(super) fn sync_network(&mut self) {
        self.network.poll();
        // (Every try that ended, not one a frame: nothing asks for another frame
        // on behalf of those that would be left waiting.)
        for _ in 0..self.network.tried.len() {
            self.take_tried_folder();
        }
        while let Some(server) = self.network.take_added() {
            let known = self
                .settings
                .network_servers
                .iter()
                .any(|s| s.location == server.location);
            if !known {
                // (As many as are kept: the one added longest ago makes room, or the
                // new one would be gone at the next start.)
                let kept = crate::app::settings::MAX_NETWORK_SERVERS;
                let servers = &mut self.settings.network_servers;
                if servers.len() >= kept {
                    servers.drain(..=servers.len() - kept);
                }
                self.settings.network_servers.push(SavedServer {
                    name: server.name,
                    location: server.location,
                });
            }
        }
    }

    /// The network view: the servers, or the folder that is open on one. (Nothing
    /// here is done through the frame's actions any more: a server's tracks are kept
    /// first, on the edit thread, which then tells the player itself.)
    pub(super) fn network_view(&mut self, ui: &mut Ui, _actions: &mut Vec<Action>) {
        let s = self.s();
        let touch = theme::touch(ui.ctx());
        if !self.network.searched {
            // The first time the view is shown: the one moment the app asks the
            // network by itself.
            self.network.search();
        }
        if self.network.server.is_none() {
            if !touch {
                self.view_title(ui, s.network, None);
            }
            self.network_servers(ui);
        } else {
            self.network_folder(ui);
        }
    }

    fn network_servers(&mut self, ui: &mut Ui) {
        let s = self.s();
        // (Wrapped: on a phone the three buttons are wider than the screen in some
        // languages. Run off its edge, the last one could not be read, and the page
        // below was laid out as wide as the row, its text off the edge too.)
        ui.horizontal_wrapped(|ui| {
            ui.add_space(4.0);
            let touch = theme::touch(ui.ctx());
            let button = |label: &str| {
                egui::Button::new(label).min_size(egui::vec2(0.0, if touch { 40.0 } else { 0.0 }))
            };
            if ui
                .add_enabled(!self.network.searching, button(s.network_search))
                .clicked()
            {
                self.network.search();
            }
            if ui.add(button(s.network_add)).clicked() {
                self.dialog = Some(super::dialogs::Dialog::AddServer {
                    name: String::new(),
                    focus: true,
                });
            }
            if ui.add(button(s.folder_add)).clicked() {
                self.folder_form = Some(super::network_folders::FolderForm::new());
            }
            if self.network.searching || self.network.adding > 0 {
                widgets::working(ui, 18.0);
                ui.label(RichText::new(s.network_searching).color(theme::dim(ui)));
            }
        });
        if self.network.add_failed {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(RichText::new(s.network_add_failed).color(ui.visuals().warn_fg_color));
            });
        }
        ui.add_space(8.0);
        self.keep_line(ui);
        let saved = self.settings.network_servers.clone();
        let found: Vec<upnp::Server> = self
            .network
            .found
            .iter()
            .filter(|server| !saved.iter().any(|s| s.location == server.location))
            .cloned()
            .collect();
        let shares = self.settings.network_folders.clone();
        let mut open_share = None;
        let mut forget_share = None;
        let mut open_saved = None;
        let mut forget = None;
        let mut open_found = None;
        egui::ScrollArea::vertical()
            .id_salt("network-servers")
            .auto_shrink(false)
            .show(ui, |ui| {
                if !shares.is_empty() {
                    section(ui, s.folder_list);
                    for (index, share) in shares.iter().enumerate() {
                        let response = row(ui, Icon::Folder, &share.name, &share.url, "", false);
                        if response.clicked() {
                            open_share = Some(index);
                        }
                        response.context_menu(|ui| {
                            if ui.button(s.network_forget).clicked() {
                                forget_share = Some(index);
                                ui.close();
                            }
                        });
                    }
                    ui.add_space(8.0);
                }
                if !saved.is_empty() {
                    section(ui, s.network_saved);
                    for (index, server) in saved.iter().enumerate() {
                        let response =
                            row(ui, Icon::Network, &server.name, &server.location, "", false);
                        if response.clicked() {
                            open_saved = Some(index);
                        }
                        response.context_menu(|ui| {
                            if ui.button(s.network_forget).clicked() {
                                forget = Some(index);
                                ui.close();
                            }
                        });
                    }
                    ui.add_space(8.0);
                }
                if !found.is_empty() {
                    section(ui, s.network_found);
                    for server in &found {
                        if row(ui, Icon::Network, &server.name, "", "", false).clicked() {
                            open_found = Some(server.clone());
                        }
                    }
                }
                if saved.is_empty()
                    && found.is_empty()
                    && shares.is_empty()
                    && !self.network.searching
                {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(s.network_none).color(theme::dim(ui)));
                    });
                }
            });
        if let Some(index) = forget_share {
            self.forget_network_folder(index);
        } else if let Some(index) = open_share {
            self.network.open_network_folder(shares[index].clone());
        } else if let Some(index) = forget {
            self.settings.network_servers.remove(index);
        } else if let Some(index) = open_saved {
            self.network.open_saved(&saved[index]);
        } else if let Some(server) = open_found {
            self.network.open(server);
        }
    }

    fn network_folder(&mut self, ui: &mut Ui) {
        let s = self.s();
        let touch = theme::touch(ui.ctx());
        let playable = self.network.playable();
        let in_folder = self.network.in_folder();
        if in_folder {
            self.look_what_is_here();
        }
        let (mut up, mut reload, mut play_all, mut queue_all) = (false, false, false, false);
        let (here, above) = self.network.place().unwrap_or_default();
        if touch {
            // The page's own bar has the way back and the folder's name (see
            // `phone_nav_title`); here only where the folder is.
            if !above.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(RichText::new(above).small().color(theme::dim(ui)))
                            .truncate(),
                    );
                });
            }
        } else {
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                up = widgets::icon_button(ui, Icon::Back, s.back, 28.0, false).clicked();
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(RichText::new(here).strong()).truncate());
                    if !above.is_empty() {
                        ui.add(
                            egui::Label::new(RichText::new(above).small().color(theme::dim(ui)))
                                .truncate(),
                        );
                    }
                });
            });
        }
        ui.add_space(4.0);
        // (In lines where they are too wide for one: beside a panel in a small window.)
        ui.horizontal_wrapped(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.add_space(4.0);
            let any = !playable.is_empty();
            let button = |label: &str| {
                egui::Button::new(label).min_size(egui::vec2(0.0, if touch { 40.0 } else { 0.0 }))
            };
            play_all = ui.add_enabled(any, button(s.play)).clicked();
            queue_all = ui.add_enabled(any, button(s.add_to_queue)).clicked();
            reload = ui.add(button(s.network_reload)).clicked();
            if self.network.loading {
                widgets::working(ui, 18.0);
            } else if in_folder && !self.network.failed {
                // (A folder inside may hold what is not here yet.)
                let mut entries = self.network.entries.iter();
                let folders = entries.any(|entry| matches!(entry, upnp::Entry::Folder(_)));
                let missing = playable.iter().any(|(_, track)| !self.is_kept(&track.url));
                self.keep_buttons(ui, folders || missing);
            }
        });
        ui.add_space(6.0);
        self.keep_line(ui);
        let mut open: Option<(String, String)> = None;
        // What to do with the track at this place among the playable ones.
        let mut act: Option<(usize, u8)> = None;
        let entries = &self.network.entries;
        match self.network.shown(self.lang) {
            Shown::Failure => {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    // A network folder says why.
                    let pinned = self
                        .network
                        .folder
                        .as_ref()
                        .is_some_and(|folder| folder.pinned.is_some());
                    let words = words_for(self.network.why.as_ref(), pinned, s);
                    ui.label(RichText::new(words).color(theme::dim(ui)));
                });
            }
            Shown::Words(words) => {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(words).color(theme::dim(ui)));
                });
            }
            // What is missing of the folder is said in a line under its entries, which
            // stays in sight however far they are scrolled.
            Shown::Entries(note) => {
                // Only the rows that are seen are made (a folder may hold thousands).
                let row_height = if touch { 56.0 } else { 34.0 };
                // (By the folder, not its depth: a folder beside the one that was left
                // opens at its own top, not where that one was scrolled to.)
                let salt = ("network-folder", &self.network.path);
                rows_with_note(ui, salt, row_height, entries.len(), note, |ui, range| {
                    for index in range {
                        let Some(entry) = entries.get(index) else {
                            break;
                        };
                        match entry {
                            upnp::Entry::Folder(folder) => {
                                let count = folder
                                    .child_count
                                    .map(|n| n.to_string())
                                    .unwrap_or_default();
                                if row(ui, Icon::Folder, &folder.title, "", &count, false).clicked()
                                {
                                    open = Some((folder.id.clone(), folder.title.clone()));
                                }
                            }
                            upnp::Entry::Item(item) => {
                                // (Its place among the playable ones, which are in the
                                // order of the entries.)
                                let place =
                                    playable.binary_search_by_key(&index, |(at, _)| *at).ok();
                                let detail = match (&item.artist, &item.album) {
                                    (Some(artist), Some(album)) => format!("{artist} — {album}"),
                                    (Some(one), None) | (None, Some(one)) => one.clone(),
                                    (None, None) if self.is_kept(&item.id) => {
                                        s.keep_here.to_string()
                                    }
                                    (None, None) => String::new(),
                                };
                                let time = place
                                    .map(|p| length(playable[p].1.duration_ms))
                                    .unwrap_or_default();
                                let response = row(
                                    ui,
                                    Icon::Note,
                                    &item.title,
                                    &detail,
                                    &time,
                                    place.is_none(),
                                );
                                let Some(place) = place else {
                                    continue;
                                };
                                // A finger plays with a tap; a pointer with two clicks,
                                // as in the song lists.
                                if (touch && response.clicked()) || response.double_clicked() {
                                    act = Some((place, 0));
                                }
                                response.context_menu(|ui| {
                                    for (what, label) in
                                        [(0u8, s.play), (1, s.play_next), (2, s.add_to_queue)]
                                    {
                                        if ui.button(label).clicked() {
                                            act = Some((place, what));
                                            ui.close();
                                        }
                                    }
                                });
                            }
                        }
                    }
                });
            }
        }
        if up {
            self.network.up();
        } else if reload {
            self.network.browse();
        } else if let Some((id, title)) = open {
            self.network.open_folder(&id, &title);
        } else if play_all || queue_all || act.is_some() {
            let tracks: Vec<RemoteTrack> = match act {
                // Playing one plays the folder from there; the other two take the one.
                Some((place, what)) if what != 0 => vec![playable[place].1.clone()],
                _ => playable.iter().map(|(_, track)| track.clone()).collect(),
            };
            self.keep_and_hand_on(
                tracks,
                match act {
                    Some((place, 0)) => HandOn::PlayFrom(place),
                    Some((_, 1)) => HandOn::PlayNext,
                    Some(_) => HandOn::Enqueue,
                    None if play_all => HandOn::PlayAll,
                    None => HandOn::Enqueue,
                },
            );
        }
    }

    /// Keeps tracks of a server (`Library::add_remote`) and hands them to the player.
    /// On the edit thread, like every write to the library's database: that may be
    /// held for long (a scan, a folder being removed), and a frame must not wait for
    /// it. What the player gets is what was kept: the song that was pressed is found
    /// by itself, not by its place among those that were given, since one before it
    /// may not have been kept; and where it was not kept itself, nothing is played in
    /// its place and that is told.
    fn keep_and_hand_on(&mut self, tracks: Vec<RemoteTrack>, then: HandOn) {
        if tracks.is_empty() {
            return;
        }
        if matches!(then, HandOn::PlayFrom(_) | HandOn::PlayAll) {
            self.plays_asked += 1;
        }
        let core = self.core.clone();
        self.edit(move |_| {
            let kept = core.library.add_remote(&tracks);
            match then.command(&kept) {
                Some(command) => {
                    core.player.send(command);
                    None
                }
                None => Some(super::AppEvent::EditFailed(LibraryError::Io(
                    std::io::Error::other("a server's tracks could not be kept"),
                ))),
            }
        });
    }

    /// The network view by words, for verification scripts (see `automation`).
    pub(super) fn network_script(&mut self, words: &str) {
        let mut parts = words.split_whitespace();
        let (verb, argument) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let number = argument.parse::<usize>().ok();
        match (verb, number) {
            ("add", _) => self.network.add_by_address(argument),
            ("up", _) => {
                self.network.up();
            }
            ("reload", _) => self.network.browse(),
            ("saved", Some(n)) => {
                if let Some(saved) = self.settings.network_servers.get(n).cloned() {
                    self.network.open_saved(&saved);
                }
            }
            ("forget", Some(n)) if n < self.settings.network_servers.len() => {
                self.settings.network_servers.remove(n);
            }
            // A network folder: `folder-add <address> [name] [password]` tries it and
            // keeps it when it answers; `folder-trust` goes on with the certificate
            // the last try was refused for; `folder-open <n>`, `folder-forget <n>`.
            ("folder-add", _) | ("folder-trust", _) => {
                let (user, password) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let pinned = match (&self.network.last_try_failed, verb) {
                    (Some(Why::Untrusted(fingerprint)), "folder-trust") => {
                        Some(fingerprint.clone())
                    }
                    _ => None,
                };
                let folder = Folder {
                    id: folders::new_id(),
                    name: String::new(),
                    url: super::network_folders::folder_address(argument),
                    user: user.to_string(),
                    pinned,
                }
                .sanitized();
                match folder {
                    Some(folder) => {
                        self.network.scripted_try = true;
                        self.network.try_folder(folder, Secret::new(password));
                    }
                    None => self.network.last_try_failed = Some(Why::Address),
                }
            }
            ("folder-open", Some(n)) => {
                if let Some(folder) = self.settings.network_folders.get(n).cloned() {
                    self.network.open_network_folder(folder);
                }
            }
            ("folder-forget", Some(n)) => self.forget_network_folder(n),
            // An album kept on the device: `keep` looks what there is and asks,
            // `keep-delete` asks as well, `keep-yes` answers, `keep-stop` ends it.
            (keep, _) if keep.starts_with("keep") => self.keep_script(keep),
            // The system's own store for passwords, tried with a password made for
            // the purpose (a verification run keeps the folders' in memory).
            ("secret-selftest", _) => {
                self.network.secret_selftest =
                    Some(crate::platform::secrets::try_system_store().map(str::to_string));
            }
            // What a tap on that entry does: into a folder, or play the folder from
            // that track.
            ("open", Some(n)) => match self.network.entries.get(n) {
                Some(upnp::Entry::Folder(folder)) => {
                    let (id, title) = (folder.id.clone(), folder.title.clone());
                    self.network.open_folder(&id, &title);
                }
                Some(upnp::Entry::Item(_)) => {
                    let playable = self.network.playable();
                    let Some(place) = playable.iter().position(|(at, _)| *at == n) else {
                        return;
                    };
                    let tracks: Vec<RemoteTrack> =
                        playable.iter().map(|(_, track)| track.clone()).collect();
                    self.keep_and_hand_on(tracks, HandOn::PlayFrom(place));
                }
                None => {}
            },
            _ => tracing::warn!(words, "net: not understood"),
        }
    }

    /// What the network view holds, for verification scripts.
    pub(super) fn network_state(&self) -> serde_json::Value {
        let network = &self.network;
        let title = |entry: &upnp::Entry| match entry {
            upnp::Entry::Folder(folder) => folder.title.clone(),
            upnp::Entry::Item(item) => item.title.clone(),
        };
        serde_json::json!({
            "server": network.server.as_ref().map(|s| s.name.clone()),
            "depth": network.path.len(),
            "entries": network.entries.len(),
            "folders": network
                .entries
                .iter()
                .filter(|e| matches!(e, upnp::Entry::Folder(_)))
                .count(),
            "playable": network.playable().len(),
            "titles": network.entries.iter().take(8).map(title).collect::<Vec<_>>(),
            "loading": network.loading,
            "failed": network.failed,
            "note": network.note(self.lang),
            "searching": network.searching,
            "found": network.found.len(),
            "adding": network.adding > 0,
            "add_failed": network.add_failed,
            "saved": self
                .settings
                .network_servers
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>(),
            // (Names, addresses and who to be there; a password is in neither the
            // settings nor here.)
            "shares": self
                .settings
                .network_folders
                .iter()
                .map(|f| serde_json::json!({
                    "name": f.name,
                    "url": f.url,
                    "user": f.user,
                    "pinned": f.pinned,
                }))
                .collect::<Vec<_>>(),
            "keep": self.keeping.state(),
            "in_share": network.in_folder(),
            "share_failed": network.why.as_ref().or(network.last_try_failed.as_ref()).map(|why| match why {
                Why::Refused => "refused".to_string(),
                Why::Untrusted(_) => "untrusted".to_string(),
                Why::Address => "address".to_string(),
                Why::NoPassword => "no password".to_string(),
                Why::Full => "full".to_string(),
                Why::Moved => "moved".to_string(),
                Why::NotFound => "not found".to_string(),
                Why::NotAFolder => "not a folder".to_string(),
                Why::NotTls => "not tls".to_string(),
                Why::PlainPassword => "plain password".to_string(),
                Why::Other(reason) => format!("other: {reason}"),
            }),
            "secret_selftest": network.secret_selftest.clone().map(|r| match r {
                Ok(done) => format!("ok: {done}"),
                Err(why) => format!("failed: {why}"),
            }),
        })
    }
}

fn section(ui: &mut Ui, title: &str) {
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(RichText::new(title).small().strong().color(theme::dim(ui)));
    });
    ui.add_space(2.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The song of a server's folder that was pressed is the one the folder plays
    /// from, though a track before it could not be kept (it was found by its place
    /// among those that were given, and a later song played in its stead); where it
    /// could not be kept itself, nothing plays in its place. The rest takes what
    /// was kept.
    #[test]
    fn the_song_that_was_pressed_is_the_one_that_plays() {
        let kept = [Some(-1), None, Some(-3), Some(-4)];
        let play = |start_index| {
            Some(Command::PlayTracks {
                tracks: vec![-1, -3, -4],
                start_index,
            })
        };
        assert_eq!(HandOn::PlayFrom(0).command(&kept), play(0));
        assert_eq!(HandOn::PlayFrom(2).command(&kept), play(1));
        assert_eq!(HandOn::PlayFrom(3).command(&kept), play(2));
        assert_eq!(HandOn::PlayFrom(1).command(&kept), None);
        assert_eq!(HandOn::PlayFrom(9).command(&kept), None);
        assert_eq!(HandOn::PlayAll.command(&kept), play(0));
        assert_eq!(
            HandOn::PlayNext.command(&kept),
            Some(Command::PlayNext(vec![-1, -3, -4]))
        );
        assert_eq!(
            HandOn::Enqueue.command(&[None, Some(-7)]),
            Some(Command::Enqueue(vec![-7]))
        );
        // None of them was kept: nothing to tell the player.
        for then in [
            HandOn::PlayFrom(0),
            HandOn::PlayAll,
            HandOn::PlayNext,
            HandOn::Enqueue,
        ] {
            assert_eq!(then.command(&[None, None]), None, "{then:?}");
            assert_eq!(then.command(&[]), None, "{then:?}");
        }
    }

    fn resource(url: &str, mime: &str) -> upnp::Resource {
        upnp::Resource {
            url: url.to_owned(),
            mime: mime.to_owned(),
            size: Some(1000),
            duration_ms: Some(61_000),
            sample_rate: Some(96_000),
            bit_depth: Some(24),
            channels: Some(2),
            converted: false,
        }
    }

    #[test]
    fn the_kind_of_file_is_told_by_what_the_server_calls_it_and_else_by_its_name() {
        assert_eq!(container_of("audio/x-flac", "http://h/1"), "flac");
        assert_eq!(container_of("audio/mpeg", "http://h/1.flac"), "mp3");
        assert_eq!(container_of("audio/x-dsd", "http://h/1"), "dff");
        // A server that calls everything by one name: the name in the address tells.
        assert_eq!(
            container_of("application/octet-stream", "http://h/a/b.M4A?x=1"),
            "m4a"
        );
        assert_eq!(container_of("audio/unknown", "http://h/a/b.aif"), "aiff");
        assert_eq!(container_of("", "http://h/stream?id=3"), "");
        assert_eq!(container_of("", "http://h/a.exe"), "");
    }

    #[test]
    fn only_audio_becomes_a_track() {
        let mut item = upnp::Item {
            id: "7".into(),
            title: "곡".into(),
            artist: Some("누구".into()),
            album: None,
            album_artist: None,
            genre: None,
            track_number: Some(2),
            art_url: None,
            audio: false,
            resources: vec![resource("http://h/7.flac", "audio/flac")],
        };
        assert!(
            remote_track("서버", &item).is_none(),
            "a picture or a video"
        );
        item.audio = true;
        let track = remote_track("서버", &item).expect("a song the player reads");
        assert_eq!(track.url, "http://h/7.flac");
        assert_eq!(
            (track.container.as_str(), track.duration_ms),
            ("flac", 61_000)
        );
        assert_eq!((track.sample_rate, track.bit_depth), (96_000, Some(24)));
        assert_eq!(
            track.album_artist, "누구",
            "the artist stands in for the album's"
        );
        // What the server only gives converted is not offered.
        item.resources[0].converted = true;
        assert!(remote_track("서버", &item).is_none());
        item.resources.clear();
        assert!(remote_track("서버", &item).is_none(), "nothing to fetch");
    }

    #[test]
    fn a_length_the_server_does_not_tell_is_left_empty() {
        assert_eq!(length(0), "");
        assert_eq!(length(61_000), "1:01");
    }
}

#[cfg(test)]
mod add_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;

    /// A media server on this device that describes itself by a name to whoever asks
    /// it anything (so its folders cannot be read: a description is no list).
    struct Described {
        address: SocketAddr,
        stop: Arc<AtomicBool>,
    }

    impl Described {
        fn start(name: &'static str) -> Described {
            let listener = TcpListener::bind("127.0.0.1:0").expect("a port on this device");
            let address = listener.local_addr().expect("the port's number");
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    // The head of the request, byte by byte to its empty line.
                    let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
                    while !head.ends_with(b"\r\n\r\n") && matches!(stream.read(&mut byte), Ok(1)) {
                        head.push(byte[0]);
                    }
                    let body = format!(
                        "<root><device><friendlyName>{name}</friendlyName>\
                         <UDN>uuid:{name}</UDN><serviceList><service>\
                         <serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>\
                         <controlURL>/ctl</controlURL></service></serviceList></device></root>"
                    );
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Described { address, stop }
        }

        fn location(&self) -> String {
            format!("http://{}/desc.xml", self.address)
        }
    }

    impl Drop for Described {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // (The thread waits for a connection: this one lets it see the word.)
            let _ = TcpStream::connect(self.address);
        }
    }

    /// Takes what the threads bring until `done` says so; a few seconds at most.
    fn poll_until(browser: &mut Browser, mut done: impl FnMut(&mut Browser) -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            browser.poll();
            if done(browser) {
                return;
            }
            assert!(Instant::now() < until, "the answer did not come");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn open_name(browser: &Browser) -> Option<&str> {
        browser.server.as_ref().map(|server| server.name.as_str())
    }

    /// A server found at the address the listener gave is opened, and handed out to
    /// be kept.
    #[test]
    fn a_server_added_by_its_address_is_opened_and_kept() {
        let one = Described::start("One");
        let mut browser = Browser::new(egui::Context::default());
        browser.add_by_address(&one.location());
        let mut kept = Vec::new();
        poll_until(&mut browser, |browser| {
            kept.extend(browser.take_added());
            !kept.is_empty()
        });
        assert_eq!(kept[0].name, "One");
        assert_eq!(open_name(&browser), Some("One"));
    }

    /// The answer to an address comes when it comes. A listener who has opened
    /// something else by then goes on looking at that: the server that was found is
    /// kept, and does not take the place of what is open.
    #[test]
    fn a_server_added_by_its_address_does_not_take_the_place_of_what_was_opened_since() {
        let one = Described::start("One");
        let mut browser = Browser::new(egui::Context::default());
        browser.add_by_address(&one.location());
        // (A server whose address is none: it is asked nothing over the network.)
        browser.open(upnp::Server {
            name: "Other".into(),
            udn: "uuid:other".into(),
            location: "other".into(),
            control_url: "other".into(),
        });
        let mut kept = Vec::new();
        poll_until(&mut browser, |browser| {
            kept.extend(browser.take_added());
            !kept.is_empty()
        });
        assert_eq!(kept[0].name, "One");
        assert_eq!(open_name(&browser), Some("Other"));
    }

    /// An address given while another is still being asked is asked too: neither of
    /// the two servers is lost. One where no server is says so.
    #[test]
    fn an_address_given_while_another_is_asked_is_not_dropped() {
        let (one, two) = (Described::start("One"), Described::start("Two"));
        let mut browser = Browser::new(egui::Context::default());
        browser.add_by_address(&one.location());
        browser.add_by_address(&two.location());
        let mut kept: Vec<String> = Vec::new();
        poll_until(&mut browser, |browser| {
            kept.extend(browser.take_added().map(|server| server.name));
            kept.len() == 2
        });
        kept.sort();
        assert_eq!(kept, ["One", "Two"]);
        assert!(!browser.add_failed);
        // (An address that is none: nothing is asked over the network.)
        browser.add_by_address("http://no address");
        poll_until(&mut browser, |browser| browser.add_failed);
        assert!(browser.take_added().is_none());
    }
}

#[cfg(test)]
mod page_tests {
    use super::*;
    use crate::i18n::{EN, KO};

    fn song(n: usize) -> upnp::Entry {
        upnp::Entry::Item(upnp::Item {
            id: format!("s{n}"),
            title: format!("Song {n}"),
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            track_number: None,
            art_url: None,
            audio: true,
            resources: vec![upnp::Resource {
                url: format!("http://h/{n}.flac"),
                mime: "audio/flac".into(),
                size: None,
                duration_ms: None,
                sample_rate: None,
                bit_depth: None,
                channels: None,
                converted: false,
            }],
        })
    }

    /// A browser with a folder of a media server open, which waits for the folder's
    /// pages (nothing is asked over the network: the pages are those of the test).
    fn waiting() -> (Browser, u64) {
        let mut browser = Browser::new(egui::Context::default());
        browser.server = Some(upnp::Server {
            name: "Test".into(),
            udn: "uuid:test".into(),
            location: "test".into(),
            control_url: "test".into(),
        });
        let ticket = browser.next_ticket();
        browser.loading = true;
        (browser, ticket)
    }

    /// Hands the browser a page of these songs, as the thread that reads a folder
    /// does; `unread`: the page stands for an entry that could not be read.
    fn page(
        browser: &mut Browser,
        ticket: u64,
        songs: std::ops::Range<usize>,
        unread: bool,
        rest: upnp::Rest,
    ) {
        let entries: Vec<upnp::Entry> = songs.map(song).collect();
        let returned = entries.len() as u32 + u32::from(unread);
        let result = Ok(upnp::Page {
            entries,
            total: 0,
            returned,
            unread,
        });
        let sent = browser.tx.send(Event::Page {
            ticket,
            result,
            rest,
        });
        assert!(sent.is_ok());
        browser.poll();
    }

    fn failure(browser: &mut Browser, ticket: u64) {
        let sent = browser.tx.send(Event::Page {
            ticket,
            result: Err("the server went away".into()),
            rest: upnp::Rest::Nothing,
        });
        assert!(sent.is_ok());
        browser.poll();
    }

    /// The pages of a folder that came before its reading failed are shown: the
    /// entries stay, with a line under them saying that not all could be read. (The
    /// buttons above them play and queue those entries; with the failure drawn in
    /// their place they acted on songs nobody saw.) A folder of which nothing was
    /// read shows the failure, and one that is read anew starts without the line.
    #[test]
    fn what_was_read_of_a_folder_stays_when_the_rest_could_not_be_read() {
        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..3, false, upnp::Rest::Follows);
        assert_eq!(browser.shown(Lang::En), Shown::Entries(None));
        failure(&mut browser, ticket);
        assert_eq!(browser.entries.len(), 3);
        assert_eq!(browser.playable().len(), 3);
        assert!(!browser.loading);
        assert_eq!(
            browser.shown(Lang::En),
            Shown::Entries(Some(EN.network_partly_read.to_string()))
        );
        assert_eq!(
            browser.shown(Lang::Ko),
            Shown::Entries(Some(KO.network_partly_read.to_string()))
        );

        // Nothing was read: the failure, in the entries' place.
        let (mut browser, ticket) = waiting();
        assert_eq!(browser.shown(Lang::En), Shown::Entries(None));
        failure(&mut browser, ticket);
        assert_eq!(browser.shown(Lang::En), Shown::Failure);

        // Read anew (from a server whose address is none: the reading fails
        // without asking the network), the folder says nothing of the last time.
        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..3, true, upnp::Rest::Follows);
        page(
            &mut browser,
            ticket,
            3..5,
            false,
            upnp::Rest::NotRead {
                read: 5000,
                of: None,
            },
        );
        assert!(browser.note(Lang::En).is_some());
        browser.browse();
        assert!(browser.entries.is_empty());
        assert_eq!(browser.note(Lang::En), None);
        browser.close();
        assert_eq!(browser.note(Lang::En), None);
    }

    /// An entry that could not be read is passed over, and the folder says so under
    /// the entries that were read. A folder that holds nothing else is not called
    /// empty; one that holds nothing at all is.
    #[test]
    fn an_entry_that_was_passed_over_is_told_under_the_folder() {
        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..2, false, upnp::Rest::Follows);
        page(&mut browser, ticket, 0..0, true, upnp::Rest::Follows);
        assert!(browser.loading);
        page(&mut browser, ticket, 3..5, false, upnp::Rest::Nothing);
        assert_eq!(browser.entries.len(), 4);
        assert!(!browser.loading);
        assert_eq!(
            browser.shown(Lang::En),
            Shown::Entries(Some(EN.network_partly_read.to_string()))
        );

        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..0, true, upnp::Rest::Nothing);
        assert_eq!(
            browser.shown(Lang::En),
            Shown::Words(EN.network_partly_read.to_string())
        );

        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..0, false, upnp::Rest::Nothing);
        assert_eq!(
            browser.shown(Lang::En),
            Shown::Words(EN.network_empty.to_string())
        );
        assert_eq!(
            browser.shown(Lang::Ko),
            Shown::Words(KO.network_empty.to_string())
        );
    }

    /// One pass of a view of this size that holds nothing but a list of 500 rows
    /// with `note` under it: where the view's room, the list and the note are.
    fn drawn(
        ctx: &egui::Context,
        size: egui::Vec2,
        note: Option<&str>,
    ) -> (egui::Rect, egui::Rect, Option<egui::Rect>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        let mut seen = None;
        let mut output = ctx.run_ui(input, |ui| {
            let room = ui.available_rect_before_wrap();
            let note = note.map(str::to_string);
            let (list, note) = rows_with_note(ui, "test", 34.0, 500, note, |ui, range| {
                for _ in range {
                    ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), Sense::hover());
                }
            });
            seen = Some((room, list, note));
        });
        // (The font texture is not drawn anywhere here.)
        output.textures_delta.clear();
        seen.expect("the view was drawn")
    }

    /// The line that says what is missing of a folder is in sight under the list:
    /// inside the view's room, below the list (which is scrolled above it, not
    /// behind it), in as many rows as its words take in a narrow view. A folder
    /// with nothing to say gives its list all the room.
    #[test]
    fn the_line_under_a_folders_entries_is_in_sight_below_the_list() {
        let words = format!(
            "{} {}",
            EN.network_partly_read,
            Lang::En.network_read_so_far(5000, None)
        );
        let mut heights = Vec::new();
        for size in [egui::vec2(900.0, 600.0), egui::vec2(220.0, 480.0)] {
            let ctx = egui::Context::default();
            for pass in 0..3 {
                let (room, list, note) = drawn(&ctx, size, Some(&words));
                let note = note.expect("a note was given");
                assert!(note.height() > 0.0 && note.width() > 0.0, "{note:?}");
                assert!(
                    room.contains_rect(note),
                    "pass {pass}: {note:?} in {room:?}"
                );
                assert!(
                    room.contains_rect(list),
                    "pass {pass}: {list:?} in {room:?}"
                );
                assert!(
                    list.bottom() <= note.top(),
                    "pass {pass}: the list ({list:?}) runs into the note ({note:?})"
                );
                assert!(list.height() >= 34.0, "pass {pass}: {list:?}");
                if pass == 2 {
                    heights.push(note.height());
                }
            }
            let (room, list, note) = drawn(&ctx, size, None);
            assert_eq!(note, None);
            assert_eq!((list.top(), list.bottom()), (room.top(), room.bottom()));
        }
        assert!(
            heights[1] > heights[0],
            "the words are wrapped in the narrow view: {heights:?}"
        );
    }

    /// A folder that holds more than is read of one says how far it was read, and
    /// of how many where its server says so. A page of another listing than the
    /// one that is awaited says nothing.
    #[test]
    fn a_folder_that_is_longer_than_is_read_says_so() {
        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..3, false, upnp::Rest::Follows);
        let rest = upnp::Rest::NotRead {
            read: 5000,
            of: Some(12_345),
        };
        page(&mut browser, ticket, 3..6, false, rest);
        assert!(!browser.loading);
        assert_eq!(
            browser.shown(Lang::En),
            Shown::Entries(Some("Showing the first 5,000 of 12,345.".into()))
        );
        assert_eq!(
            browser.shown(Lang::Ko),
            Shown::Entries(Some("전체 12,345개 중 처음 5,000개만 표시합니다.".into()))
        );

        // The server does not say how many there are; and an entry was passed over.
        let (mut browser, ticket) = waiting();
        page(&mut browser, ticket, 0..0, true, upnp::Rest::Follows);
        let rest = upnp::Rest::NotRead {
            read: 5000,
            of: None,
        };
        page(&mut browser, ticket - 1, 0..3, false, rest);
        assert!(browser.entries.is_empty(), "a page of an earlier listing");
        assert!(browser.loading);
        page(&mut browser, ticket, 0..3, false, rest);
        assert_eq!(
            browser.shown(Lang::En),
            Shown::Entries(Some(format!(
                "{} Showing only the first 5,000. The folder may hold more.",
                EN.network_partly_read
            )))
        );
        assert_eq!(
            browser.shown(Lang::Ko),
            Shown::Entries(Some(format!(
                "{} 처음 5,000개만 표시합니다. 폴더에 항목이 더 있을 수 있습니다.",
                KO.network_partly_read
            )))
        );
    }
}

#[cfg(test)]
mod folder_tests {
    use super::*;

    /// A network folder's files are shown like a server's songs: the music among
    /// them, by its name, whatever the address begins with.
    #[test]
    fn a_folders_music_files_are_songs_and_the_rest_is_left_out() {
        let entry = |name: &str, folder: bool| dav::Entry {
            name: name.to_string(),
            url: format!("https://nas.local:5006/music/{}", name.replace(' ', "%20")),
            folder,
            size: (!folder).then_some(1_000),
        };
        let page = folder_page(vec![
            entry("Albums", true),
            entry("01 First.flac", false),
            entry("02 Second.WV", false),
            entry("cover.jpg", false),
            entry("notes.txt", false),
            entry("book.m4b", false),
            entry("old.mp2", false),
            entry("noextension", false),
            entry("sung.mka", false),
            entry("web.webm", false),
        ]);
        let titles: Vec<String> = page
            .entries
            .iter()
            .map(|entry| match entry {
                upnp::Entry::Folder(folder) => format!("[{}]", folder.title),
                upnp::Entry::Item(item) => item.title.clone(),
            })
            .collect();
        assert_eq!(
            titles,
            [
                "[Albums]",
                "01 First",
                "02 Second",
                "book",
                "old",
                "sung",
                "web"
            ]
        );
        // Each can be queued, with its address as it is and the kind its name says.
        let tracks: Vec<RemoteTrack> = page
            .entries
            .iter()
            .filter_map(|entry| match entry {
                upnp::Entry::Item(item) => remote_track("NAS", item),
                upnp::Entry::Folder(_) => None,
            })
            .collect();
        assert_eq!(tracks.len(), 6);
        assert_eq!(
            tracks[0].url,
            "https://nas.local:5006/music/01%20First.flac"
        );
        assert_eq!(
            tracks
                .iter()
                .map(|t| t.container.as_str())
                .collect::<Vec<_>>(),
            ["flac", "wv", "m4a", "mp3", "mka", "mka"]
        );
        assert_eq!(tracks[0].server, "NAS");
    }

    /// A folder that holds more than is taken of one says so under its songs, like a
    /// media server's. Where nothing of what was taken is music there is no number to
    /// give; it is not called empty, though.
    #[test]
    fn a_network_folder_that_is_longer_than_is_read_says_so() {
        let shown = |names: &[&str], cut: bool| {
            let mut browser = Browser::new(egui::Context::default());
            browser.loading = true;
            let entries = names.iter().map(|name| dav::Entry {
                name: name.to_string(),
                url: format!("https://nas.local:5006/music/{name}"),
                folder: false,
                size: None,
            });
            let sent = browser.tx.send(Event::FolderPage {
                ticket: 0,
                result: Ok((folder_page(entries.collect()), cut)),
            });
            assert!(sent.is_ok());
            browser.poll();
            assert!(!browser.loading);
            browser.shown(Lang::En)
        };
        let songs = ["a.flac", "b.mp3", "cover.jpg"];
        assert_eq!(shown(&songs, false), Shown::Entries(None));
        let more = Lang::En.network_read_so_far(2, None);
        assert_eq!(shown(&songs, true), Shown::Entries(Some(more)));
        let words = |text: &str| Shown::Words(text.to_string());
        let strings = Lang::En.strings();
        assert_eq!(shown(&["c.jpg"], false), words(strings.network_empty));
        assert_eq!(shown(&["c.jpg"], true), words(strings.network_partly_read));
    }

    /// A try the listener has left behind (its form was closed, or another address
    /// is being tried by now) can end in the same frame as the try the form waits
    /// for. Each is handed out, in the order they ended in: the one that ended last
    /// does not take the other's place. (It did, and where it was the one left
    /// behind, the form went on saying that it was asking the server.)
    #[test]
    fn every_try_that_ended_is_handed_out() {
        let mut browser = Browser::new(egui::Context::default());
        let ended = [("of-the-form", Ok(())), ("left-behind", Err(Why::NotFound))];
        for (id, result) in ended.clone() {
            let folder = Folder {
                id: id.to_string(),
                name: String::new(),
                url: format!("https://nas.local:5006/{id}/"),
                user: String::new(),
                pinned: None,
            };
            let sent = browser.tx.send(Event::Tried {
                folder,
                password: Secret::new(""),
                result,
            });
            assert!(sent.is_ok());
        }
        browser.poll();
        let mut handed_out = Vec::new();
        while let Some((folder, _, result)) = browser.take_tried() {
            handed_out.push((folder.id, result));
        }
        let ended = ended.map(|(id, result)| (id.to_string(), result));
        assert_eq!(handed_out, ended);
    }

    #[test]
    fn a_failure_says_what_the_listener_can_do_about_it() {
        assert_eq!(why_of(NetError::Status(401)), Why::Refused);
        assert_eq!(why_of(NetError::Status(403)), Why::Refused);
        assert_eq!(
            why_of(NetError::Untrusted {
                fingerprint: "ab".into()
            }),
            Why::Untrusted("ab".into())
        );
        // An address the server sends on to and that is not followed, a path it
        // does not have, a page that is no folder, a port that does not speak TLS.
        assert_eq!(why_of(NetError::BadAddress), Why::Moved);
        assert_eq!(why_of(NetError::Status(301)), Why::Moved);
        assert_eq!(why_of(NetError::Status(404)), Why::NotFound);
        assert_eq!(why_of(NetError::Status(200)), Why::NotAFolder);
        assert_eq!(why_of(NetError::Status(405)), Why::NotAFolder);
        assert_eq!(
            why_of(NetError::BadResponse(dav::NOT_A_LISTING)),
            Why::NotAFolder
        );
        assert_eq!(
            why_of(NetError::BadResponse(crate::net::tls::NOT_TLS)),
            Why::NotTls
        );
        assert!(matches!(why_of(NetError::Status(500)), Why::Other(_)));
        assert!(matches!(why_of(NetError::Timeout), Why::Other(_)));
    }
}
