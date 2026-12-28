//! Keeping an album of a network folder on the device, in the network view (see
//! `app::keep`): what there is to fetch is looked up first and asked about, then it is
//! fetched on a thread of its own while the listener goes on, one folder after the
//! other. How far it is stands above the folders; the end is told wherever one is.
use super::dialogs::Dialog;
use super::{OneumApp, theme, widgets};
use crate::app::keep::{End, Keeper, Outcome, Plan, Progress, SPARE_BYTES, holds_music};
use crate::library::{Library, LibraryError};
use crate::net::upnp;
use eframe::egui::{self, RichText, Ui};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How often the line that tells how far it is is drawn anew.
const TELL_EVERY: Duration = Duration::from_millis(250);

/// A folder that is being fetched, or waits for it.
struct Job {
    name: String,
    /// Where the folder goes on the device.
    place: PathBuf,
    plan: Plan,
    progress: Progress,
}

/// What is on the device of the folder that is open.
#[derive(Default)]
struct Here {
    /// The addresses of its songs that are.
    songs: HashSet<String>,
    /// Something of it or of a folder in it is.
    any: bool,
}

/// What `Here` was made of: the listing, and how often something came or went.
type Stand = (u64, usize, usize);

/// What a folder holds that can be kept.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Found {
    pub(super) name: String,
    pub(super) place: PathBuf,
    pub(super) plan: Plan,
    /// The room there is on the device.
    pub(super) room: Option<u64>,
}

enum Event {
    /// What a folder holds was looked up.
    Found(Result<Option<Found>, super::network::Why>),
    Here {
        stand: Stand,
        here: Here,
    },
    Ended {
        job: Arc<Job>,
        outcome: Outcome,
    },
    /// What was kept has been deleted; or not all of it.
    Removed {
        all: bool,
    },
}

pub(super) struct Keeping {
    keeper: Keeper,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    /// A folder is being looked through; true in it: no longer wanted.
    looking: Option<Arc<AtomicBool>>,
    /// What was found, to be asked about as soon as no other question is open.
    found: Option<Found>,
    /// What is fetched, the first of them now.
    jobs: Arc<Mutex<VecDeque<Arc<Job>>>>,
    here: Here,
    /// What `here` tells of, and whether it is being made.
    stands: Option<Stand>,
    asking: bool,
    /// Counts what came and what went.
    changes: usize,
    /// The last job that ended (for verification).
    last: Option<(String, Outcome)>,
}

fn lock(jobs: &Mutex<VecDeque<Arc<Job>>>) -> MutexGuard<'_, VecDeque<Arc<Job>>> {
    jobs.lock().unwrap_or_else(|p| p.into_inner())
}

/// Tells the library of files that are in their place. The folder they lie in is made a
/// music folder of it with the first of them (on an iPhone it lies in one).
fn take_in(library: &Library, keeper: &Keeper, files: &[PathBuf]) {
    match library.add_folder(keeper.root()) {
        Ok(_) | Err(LibraryError::AlreadyAdded | LibraryError::InsideExistingFolder(_)) => {}
        Err(error) => tracing::warn!(%error, "the folder for kept music was not added"),
    }
    library.files_came(files);
}

impl Keeping {
    pub(super) fn new(root: &Path) -> Self {
        let (tx, rx) = channel();
        let keeper = Keeper::new(root);
        keeper.tidy();
        Self {
            keeper,
            tx,
            rx,
            looking: None,
            found: None,
            jobs: Arc::default(),
            here: Here::default(),
            stands: None,
            asking: false,
            changes: 0,
            last: None,
        }
    }

    pub(super) fn keeper(&self) -> &Keeper {
        &self.keeper
    }

    /// The folder that is being fetched, and how many wait after it.
    fn running(&self) -> Option<(Arc<Job>, usize)> {
        let jobs = lock(&self.jobs);
        Some((jobs.front()?.clone(), jobs.len() - 1))
    }

    fn stop_looking(&mut self) {
        if let Some(looking) = self.looking.take() {
            looking.store(true, Ordering::Release);
        }
    }

    /// Stops the fetching of what goes into `place` or into a folder of it, now or
    /// later.
    pub(super) fn stop_into(&self, place: &Path) {
        let touches = |job: &Job| job.place.starts_with(place) || place.starts_with(&job.place);
        let mut jobs = lock(&self.jobs);
        let running = jobs.pop_front();
        jobs.retain(|job| !touches(job));
        if let Some(running) = running {
            if touches(&running) {
                running.progress.stop();
            }
            // (Taken off the queue by the thread that is at it.)
            jobs.push_front(running);
        }
    }

    /// Whether the folder that is kept at `place` is being fetched or waits for it.
    fn on_its_way(&self, place: &Path) -> bool {
        lock(&self.jobs)
            .iter()
            .any(|job| place.starts_with(&job.place) && !job.progress.stopped())
    }

    pub(super) fn state(&self) -> serde_json::Value {
        let running = self.running().map(|(job, waiting)| {
            serde_json::json!({
                "name": job.name,
                "songs": job.progress.songs.load(Ordering::Relaxed),
                "of": job.plan.songs_to_come(),
                "bytes": job.progress.bytes.load(Ordering::Relaxed),
                "of_bytes": job.plan.bytes,
                "waiting": waiting,
            })
        });
        serde_json::json!({
            "looking": self.looking.is_some(),
            "running": running,
            "here": self.here.songs.len(),
            "any": self.here.any,
            "last": self.last.as_ref().map(|(name, outcome)| serde_json::json!({
                "name": name,
                "end": format!("{:?}", outcome.end),
                "songs": outcome.songs,
                "missed": outcome.missed,
            })),
        })
    }
}

impl OneumApp {
    /// Every frame, also with the view not shown: what the threads have to say.
    pub(super) fn sync_keeping(&mut self) {
        while let Ok(event) = self.keeping.rx.try_recv() {
            match event {
                Event::Found(result) => {
                    self.keeping.looking = None;
                    self.found(result);
                }
                Event::Here { stand, here } => {
                    self.keeping.asking = false;
                    self.keeping.stands = Some(stand);
                    self.keeping.here = here;
                }
                Event::Ended { job, outcome } => {
                    self.keeping.changes += 1;
                    self.keeping.last = Some((job.name.clone(), outcome));
                    let text = self.lang.keep_ended(&job.name, outcome);
                    match outcome.end {
                        End::Done if outcome.missed == 0 => self.info_toast(text),
                        End::Stopped => self.info_toast(text),
                        _ => self.warn_toast(text),
                    }
                }
                Event::Removed { all } => {
                    self.keeping.changes += 1;
                    if all {
                        self.info_toast(self.s().keep_removed);
                    } else {
                        self.warn_toast(self.s().keep_not_removed);
                    }
                }
            }
        }
        // (Not over another question, nor over a form: see `UiRequest::goes_ahead`.)
        if self.keeping.found.is_some() && self.dialog.is_none() && !self.form_open() {
            self.dialog = self.keeping.found.take().map(Dialog::Keep);
        }
    }

    /// What a folder holds is known: whether to fetch it is asked next.
    fn found(&mut self, result: Result<Option<Found>, super::network::Why>) {
        let s = self.s();
        match result {
            // (Stopped.)
            Ok(None) => {}
            Ok(Some(found)) if found.plan.songs == 0 => self.warn_toast(s.keep_no_songs),
            Ok(Some(found)) if found.plan.files.is_empty() => self.info_toast(s.keep_all_here),
            Ok(Some(found)) => self.keeping.found = Some(found),
            Err(why) => self.warn_toast(super::network::words_for(Some(&why), false, s)),
        }
    }

    /// Looks what the open folder holds, to ask about it.
    pub(super) fn look_at_folder(&mut self) {
        let Some((name, url)) = self.network.open_place() else {
            return;
        };
        let Some(place) = self.keeping.keeper.place(&url) else {
            return;
        };
        if self.keeping.looking.is_some() {
            return;
        }
        let gone = Arc::new(AtomicBool::new(false));
        let (stop, keeper) = (gone.clone(), self.keeping.keeper.clone());
        let (tx, core) = (self.keeping.tx.clone(), self.core.clone());
        let spawned = std::thread::Builder::new()
            .name("oneum-keep-look".into())
            .spawn(move || {
                let result = match keeper.plan(&url, || !stop.load(Ordering::Acquire)) {
                    Ok(plan) => Ok(plan.map(|plan| Found {
                        name,
                        place,
                        plan,
                        room: keeper.room(),
                    })),
                    Err(error) => Err(super::network::why_of(error)),
                };
                if !stop.load(Ordering::Acquire) {
                    let _ = tx.send(Event::Found(result));
                    core.request_repaint();
                }
            });
        match spawned {
            Ok(_) => self.keeping.looking = Some(gone),
            Err(_) => self.warn_toast(self.s().notice_generic_error),
        }
    }

    /// Fetches what was planned, after what is being fetched.
    pub(super) fn keep_folder(&mut self, found: Found) {
        let job = Arc::new(Job {
            name: found.name,
            place: found.place,
            plan: found.plan,
            progress: Progress::default(),
        });
        let first = {
            let mut jobs = lock(&self.keeping.jobs);
            jobs.push_back(job);
            jobs.len() == 1
        };
        if !first {
            // (The thread that is at work takes it next.)
            return;
        }
        let (jobs, keeper) = (self.keeping.jobs.clone(), self.keeping.keeper.clone());
        let (tx, core) = (self.keeping.tx.clone(), self.core.clone());
        let spawned = std::thread::Builder::new()
            .name("oneum-keep".into())
            .spawn(move || {
                loop {
                    let Some(job) = lock(&jobs).front().cloned() else {
                        return;
                    };
                    let library = &core.library;
                    let outcome = keeper.fetch(&job.plan, &job.progress, |files| {
                        crate::platform::device_backup::leave_out(keeper.root());
                        take_in(library, &keeper, files);
                    });
                    let _ = tx.send(Event::Ended { job, outcome });
                    core.request_repaint();
                    let mut jobs = lock(&jobs);
                    jobs.pop_front();
                    // (Under the same lock: a folder that is added from now on finds
                    // nothing at work and starts it anew.)
                    if jobs.is_empty() {
                        return;
                    }
                }
            });
        if spawned.is_err() {
            lock(&self.keeping.jobs).clear();
            self.warn_toast(self.s().notice_generic_error);
        }
    }

    /// Deletes from the device what is kept at `place` (the listener has said yes).
    pub(super) fn delete_kept(&mut self, place: PathBuf) {
        self.keeping.stop_into(&place);
        let (keeper, tx) = (self.keeping.keeper.clone(), self.keeping.tx.clone());
        self.edit(move |library| {
            let _held = keeper.hold();
            let gone = keeper.remove(&place);
            library.files_went(&gone);
            let all = !holds_music(&place);
            let _ = tx.send(Event::Removed { all });
            None
        });
    }

    /// The buttons of the open folder, among its others.
    pub(super) fn keep_buttons(&mut self, ui: &mut Ui, anything_to_keep: bool) {
        let s = self.s();
        let touch = theme::touch(ui.ctx());
        let button = |label: &str| {
            egui::Button::new(label).min_size(egui::vec2(0.0, if touch { 40.0 } else { 0.0 }))
        };
        if self.keeping.looking.is_some() {
            widgets::working(ui, 18.0);
            ui.label(RichText::new(s.keep_looking).color(theme::dim(ui)));
            if ui.add(button(s.keep_stop)).clicked() {
                self.keeping.stop_looking();
            }
        } else if anything_to_keep
            && !self.open_folder_comes()
            && ui.add(button(s.keep_on_device)).clicked()
        {
            self.look_at_folder();
        }
        if self.keeping.here.any && ui.add(button(s.keep_remove)).clicked() {
            self.ask_to_delete_kept();
        }
    }

    /// Whether the open folder is being fetched, or waits for it.
    fn open_folder_comes(&self) -> bool {
        let place = (self.network.open_place())
            .and_then(|(_, address)| self.keeping.keeper.place(&address));
        place.is_some_and(|place| self.keeping.on_its_way(&place))
    }

    /// Asks whether what is kept of the open folder is to be deleted.
    pub(super) fn ask_to_delete_kept(&mut self) {
        let place = self
            .network
            .open_place()
            .and_then(|(name, url)| Some((name, self.keeping.keeper.place(&url)?)));
        if let Some((name, place)) = place {
            self.dialog = Some(Dialog::DeleteKept { name, place });
        }
    }

    /// How far the fetching is, in a line with a button that ends it.
    pub(super) fn keep_line(&mut self, ui: &mut Ui) {
        let Some((job, waiting)) = self.keeping.running() else {
            return;
        };
        let s = self.s();
        let stopping = job.progress.stopped();
        let text = if stopping {
            s.keep_stopping.to_string()
        } else {
            self.lang.keep_progress(
                &job.name,
                [
                    job.progress.songs.load(Ordering::Relaxed),
                    job.plan.songs_to_come(),
                ],
                [
                    job.progress.bytes.load(Ordering::Relaxed),
                    if job.plan.unsized_files {
                        0
                    } else {
                        job.plan.bytes
                    },
                ],
                waiting,
            )
        };
        let touch = theme::touch(ui.ctx());
        let mut stop = false;
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            widgets::working(ui, 18.0);
            let size = egui::vec2(0.0, if touch { 40.0 } else { 0.0 });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(4.0);
                let button = egui::Button::new(s.keep_stop).min_size(size);
                stop = ui.add_enabled(!stopping, button).clicked();
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(text).wrap());
                });
            });
        });
        ui.add_space(6.0);
        if stop {
            // (This one: the next that waits is fetched then.)
            job.progress.stop();
        }
        ui.ctx().request_repaint_after(TELL_EVERY);
    }

    /// Whether the song at an address is on the device.
    pub(super) fn is_kept(&self, url: &str) -> bool {
        self.keeping.here.songs.contains(url)
    }

    /// Looks again which songs of the open folder are on the device, where the folder is
    /// another one, or something came or went since.
    pub(super) fn look_what_is_here(&mut self) {
        let Some((_, folder)) = self.network.open_place() else {
            return;
        };
        let came = self
            .keeping
            .running()
            .map_or(0, |(job, _)| job.progress.songs.load(Ordering::Relaxed));
        let (ticket, entries) = self.network.listed();
        let stand = (ticket, self.keeping.changes, came);
        if self
            .keeping
            .stands
            .is_some_and(|(known, ..)| known != ticket)
        {
            // (What was there of another folder is nothing of this one.)
            self.keeping.here = Here::default();
            self.keeping.stands = None;
        }
        if self.keeping.asking || self.keeping.stands == Some(stand) || self.network.is_loading() {
            return;
        }
        let songs: Vec<(String, Option<u64>)> = entries
            .iter()
            .filter_map(|entry| match entry {
                upnp::Entry::Item(item) => {
                    let file = item.resources.first()?;
                    Some((file.url.clone(), file.size))
                }
                upnp::Entry::Folder(_) => None,
            })
            .collect();
        let (keeper, tx) = (self.keeping.keeper.clone(), self.keeping.tx.clone());
        let core = self.core.clone();
        self.keeping.asking = std::thread::Builder::new()
            .name("oneum-keep-here".into())
            .spawn(move || {
                let here = Here {
                    any: keeper.holds_any(&folder),
                    songs: songs
                        .into_iter()
                        .filter(|(url, size)| keeper.holds(url, *size))
                        .map(|(url, _)| url)
                        .collect(),
                };
                let _ = tx.send(Event::Here { stand, here });
                core.request_repaint();
            })
            .is_ok();
    }

    /// The words of the question before a folder is fetched.
    pub(super) fn keep_question(&self, found: &Found) -> String {
        let (s, plan) = (self.s(), &found.plan);
        let amount = (self.lang).keep_amount(plan.songs_to_come(), plan.bytes, plan.unsized_files);
        let mut body = format!("{}\n{amount}", found.name);
        if plan.songs_here > 0 {
            body.push_str(&format!(" · {}", self.lang.keep_already(plan.songs_here)));
        }
        let mut more = |words: &str| {
            body.push_str("\n\n");
            body.push_str(words);
        };
        more(s.keep_body);
        if plan.unread > 0 || plan.cut {
            more(s.keep_not_all);
        }
        let needed = plan.bytes.saturating_add(SPARE_BYTES);
        if let Some(room) = found.room.filter(|room| *room < needed) {
            more(&self.lang.keep_no_room(room.saturating_sub(SPARE_BYTES)));
        }
        body
    }

    /// The commands of the verification scripts (`net keep…`).
    pub(super) fn keep_script(&mut self, what: &str) {
        match what {
            "keep" => self.look_at_folder(),
            "keep-stop" => {
                self.keeping.stop_looking();
                if let Some((job, _)) = self.keeping.running() {
                    job.progress.stop();
                }
            }
            "keep-delete" => self.ask_to_delete_kept(),
            // The answer to the question that is open.
            "keep-yes" => match self.dialog.take() {
                Some(Dialog::Keep(found)) => self.keep_folder(found),
                Some(Dialog::DeleteKept { place, .. }) => self.delete_kept(place),
                other => self.dialog = other,
            },
            _ => tracing::warn!(what, "net: not understood"),
        }
    }
}

/// Of the songs that have left the library (by their paths), deletes the files that are
/// kept.
pub(super) fn delete_files_of(library: &Library, keeper: &Keeper, gone: &[PathBuf]) {
    if !gone.iter().any(|file| file.starts_with(keeper.root())) {
        return;
    }
    let snapshot = library.snapshot();
    let files = keeper.files_of(gone, |sheet| {
        let mut tracks = snapshot.tracks.iter();
        tracks.any(|track| crate::library::cue::sheet_of(&track.path) == Some(sheet))
    });
    let _held = keeper.hold();
    keeper.remove_files(&files);
}
