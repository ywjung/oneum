//! What the Windows side decides without asking the system: how a start of the app
//! comes to run or to leave, how a path is named to File Explorer, and when the media
//! overlay is told where a song is. Kept apart from `windows` (which is only built for
//! Windows) so that it is tested on every system.
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

/// How often the media overlay is told where the song is that plays. It shows the
/// position it was told and does not move it by itself; Microsoft asks for this
/// about every five seconds.
const TIMELINE_EVERY: Duration = Duration::from_secs(5);

/// In how long the media overlay is to be told the position again, `since_told` after
/// it was told last. `None`: not until something changes (nothing moves in a pause).
pub(super) fn timeline_due_in(playing: bool, since_told: Duration) -> Option<Duration> {
    playing.then(|| TIMELINE_EVERY.saturating_sub(since_told))
}

/// The position to tell the media overlay for a song of `duration_s` seconds that was
/// at `told_s` `elapsed_s` seconds ago: not beyond its end, which the overlay would
/// take for a mistake. (A length of nothing is one that is not known.)
pub(super) fn timeline_position(
    told_s: f64,
    playing: bool,
    rate: f64,
    elapsed_s: f64,
    duration_s: f64,
) -> f64 {
    let now = super::position_since(told_s, playing, rate, elapsed_s);
    if duration_s > 0.0 {
        now.min(duration_s)
    } else {
        now
    }
}

/// Who holds the mark of the OnEum that runs (see `windows::hidden::holder`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holder {
    /// This start of the app: no other one lives.
    This,
    /// Another start of the app, which lives.
    Another,
    /// The system would not say.
    Unknown,
}

/// What came of offering the files a start was to open to an OnEum that runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Offer {
    /// A window took them.
    Taken,
    /// No window answered (yet: an app that is still opening its library has none).
    NotYet,
    /// There is a window, and the system does not let this start talk to it (the
    /// OnEum that runs was started with other rights, as administrator). Waiting
    /// changes nothing about that.
    Refused,
}

/// What a start of the app does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Start {
    /// It is the app from here on.
    Run,
    /// It ends: another OnEum is the app, and has what this start was to open.
    Leave,
    /// It ends, and says so first: another OnEum is the app, and did not take what
    /// this start was to open.
    GiveUp,
}

/// Decides what a start of the app does: one OnEum at a time has the library (its
/// database, its settings, the session it saves), so a start beside another gives it
/// the files it was started with and leaves.
///
/// `holder` looks who holds the mark of the OnEum that runs, waiting a moment for it;
/// `hand_over` offers the files to an OnEum whose window answers, and says what came
/// of it; `patience_over` says whether this start has waited as long as it will.
///
/// Whether another OnEum lives is told by the mark, not by whether a window answers:
/// an app that is still opening its library has no window that answers yet, and two
/// starts at the same moment find no window at all. A start that did not get the mark
/// waits for the one that did, to take the files or to be gone, and does not run
/// beside it however long that takes. Only an OnEum from before there was a mark (an
/// older version that is still open) is told by its window alone: the start that got
/// the mark offers its files once, and leaves if a window took them.
///
/// A start that leaves without its files having been taken gives up
/// ([`Start::GiveUp`]): whoever started it is told, since nothing else would show
/// that the start came to nothing.
pub(super) fn settle(
    mut holder: impl FnMut() -> Holder,
    mut hand_over: impl FnMut() -> Offer,
    mut patience_over: impl FnMut() -> bool,
) -> Start {
    loop {
        match holder() {
            // No OnEum that keeps the mark lives, or the one that did is gone. One
            // that knows no mark may still be open (a version from before there was
            // one): its window takes the files as it always did, and then this start
            // does not run beside it. An OnEum that keeps the mark holds it for as
            // long as it has a window, so a window that answers here is of one that
            // keeps none.
            Holder::This => {
                return match hand_over() {
                    Offer::Taken => Start::Leave,
                    Offer::NotYet | Offer::Refused => Start::Run,
                };
            }
            // One lives. It takes the files once its window answers; one that never
            // does (it hangs) is not waited for without end, one that may not be
            // talked to is not waited for at all, and neither is joined.
            Holder::Another => match hand_over() {
                Offer::Taken => return Start::Leave,
                Offer::Refused => return Start::GiveUp,
                Offer::NotYet => {
                    if patience_over() {
                        return Start::GiveUp;
                    }
                }
            },
            // No mark to go by: what a window says is all there is. Without one that
            // takes the files this start runs, since an app that cannot be started
            // at all would be the worse failure.
            Holder::Unknown => {
                return match hand_over() {
                    Offer::Taken => Start::Leave,
                    Offer::NotYet | Offer::Refused => Start::Run,
                };
            }
        }
    }
}

/// What stands behind `explorer.exe` on its command line to have File Explorer show
/// `path`: a folder is opened, a file is selected in its folder.
///
/// Explorer reads its command line itself and splits it at commas, so the path stands
/// in quotation marks of its own, written as it is. (The standard library puts them
/// only around an argument with a space in it: a folder "Bach,J.S" was two things to
/// Explorer, and it opened another place.)
///
/// `None` for a path that names nothing on Windows: an empty one, and one with a
/// quotation mark in it, which no file's name has there and behind which Explorer
/// would read words of its own (another path to open).
pub(super) fn explorer_arguments(path: &Path, folder: bool) -> Option<OsString> {
    let spelled = path.as_os_str();
    if spelled.is_empty() || spelled.as_encoded_bytes().contains(&b'"') {
        return None;
    }
    let mut arguments = OsString::from(if folder { "\"" } else { "/select,\"" });
    arguments.push(spelled);
    arguments.push("\"");
    Some(arguments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Looks at the mark that see what `seen` says, one after the other, and `Another`
    /// from then on; `asked` counts them.
    /// The position in the media overlay goes on while a song plays: it is told again
    /// every few seconds. (It was told when something changed, and stood still for the
    /// whole song after that.)
    #[test]
    fn the_overlay_is_told_the_position_again_while_a_song_plays() {
        let due = |playing, since_ms| timeline_due_in(playing, Duration::from_millis(since_ms));
        assert_eq!(due(true, 0), Some(Duration::from_secs(5)));
        assert_eq!(due(true, 4_000), Some(Duration::from_secs(1)));
        // Late (the computer was busy, or slept): now.
        assert_eq!(due(true, 5_000), Some(Duration::ZERO));
        assert_eq!(due(true, 60_000), Some(Duration::ZERO));
        // Nothing moves in a pause, and nobody is woken for it.
        assert_eq!(due(false, 0), None);
        assert_eq!(due(false, 60_000), None);
    }

    #[test]
    fn the_overlay_is_told_where_the_song_is_by_now() {
        assert_eq!(timeline_position(10.0, true, 1.0, 5.0, 200.0), 15.0);
        // At the speed it is played at.
        assert_eq!(timeline_position(10.0, true, 1.5, 4.0, 200.0), 16.0);
        assert_eq!(timeline_position(10.0, false, 1.5, 4.0, 200.0), 10.0);
        // Not beyond the end; and where the length is not known, on.
        assert_eq!(timeline_position(198.0, true, 1.0, 5.0, 200.0), 200.0);
        assert_eq!(timeline_position(198.0, true, 1.0, 5.0, 0.0), 203.0);
    }

    fn looks<'a>(seen: &'a [Holder], asked: &'a Cell<usize>) -> impl FnMut() -> Holder + 'a {
        move || {
            let at = asked.get();
            asked.set(at + 1);
            seen.get(at).copied().unwrap_or(Holder::Another)
        }
    }

    /// The first start is the app at once: it has the mark, no window takes its
    /// files (they are offered once, for an app from before there was a mark), and
    /// nothing is waited for.
    #[test]
    fn the_first_start_runs_without_waiting_for_another() {
        let (asked, offered) = (Cell::new(0), Cell::new(0));
        let start = settle(
            looks(&[Holder::This], &asked),
            || {
                offered.set(offered.get() + 1);
                Offer::NotYet
            },
            || panic!("nothing is waited for"),
        );
        assert_eq!(start, Start::Run);
        assert_eq!((asked.get(), offered.get()), (1, 1));
    }

    /// An OnEum from before there was a mark (an older version that is still open)
    /// holds none: the mark is this start's at once. Its window answers all the same,
    /// and the start gives it the files and leaves, as starts did before the mark.
    #[test]
    fn a_start_beside_an_app_from_before_the_mark_hands_its_files_over_and_leaves() {
        let asked = Cell::new(0);
        let start = settle(looks(&[Holder::This], &asked), || Offer::Taken, || false);
        assert_eq!(start, Start::Leave);
        assert_eq!(asked.get(), 1);
    }

    /// A start beside an app whose window answers gives it the files and leaves.
    #[test]
    fn a_start_beside_a_running_app_hands_its_files_over_and_leaves() {
        let asked = Cell::new(0);
        let start = settle(looks(&[], &asked), || Offer::Taken, || false);
        assert_eq!(start, Start::Leave);
        assert_eq!(asked.get(), 1);
    }

    /// The app that runs may still be starting (a large library is opened before its
    /// window answers), or two starts came at the same moment: the one that did not
    /// get the mark waits until its files are taken. It never runs beside the other.
    #[test]
    fn a_start_waits_for_an_app_that_is_still_starting() {
        let (asked, offered) = (Cell::new(0), Cell::new(0));
        let start = settle(
            looks(&[], &asked),
            || {
                offered.set(offered.get() + 1);
                if offered.get() == 6 {
                    Offer::Taken
                } else {
                    Offer::NotYet
                }
            },
            || false,
        );
        assert_eq!(start, Start::Leave);
        assert_eq!((asked.get(), offered.get()), (6, 6));
    }

    /// An app that lives and never answers: the start beside it gives up after its
    /// patience and leaves. Two programs on one library are worse than a file that
    /// was not opened; but it is not the leaving of a start whose files were taken:
    /// this one has to say that nothing came of it.
    #[test]
    fn a_start_never_runs_beside_an_app_that_does_not_answer() {
        let (asked, waited) = (Cell::new(0), Cell::new(0));
        let start = settle(
            looks(&[], &asked),
            || Offer::NotYet,
            || {
                waited.set(waited.get() + 1);
                waited.get() == 40
            },
        );
        assert_eq!(start, Start::GiveUp);
        assert_eq!(asked.get(), 40);
    }

    /// An app that lives and may not be talked to (it was started as administrator,
    /// this start was not): no waiting changes that. The start gives up at once and
    /// says so, instead of waiting out its patience where nobody sees it.
    #[test]
    fn a_start_beside_an_app_it_may_not_talk_to_gives_up_at_once() {
        let asked = Cell::new(0);
        let start = settle(
            looks(&[], &asked),
            || Offer::Refused,
            || panic!("nothing is waited for"),
        );
        assert_eq!(start, Start::GiveUp);
        assert_eq!(asked.get(), 1);
        // While that app has no window yet, the start waits as beside any other.
        let (asked, offered) = (Cell::new(0), Cell::new(0));
        let start = settle(
            looks(&[], &asked),
            || {
                offered.set(offered.get() + 1);
                if offered.get() == 3 {
                    Offer::Refused
                } else {
                    Offer::NotYet
                }
            },
            || false,
        );
        assert_eq!(start, Start::GiveUp);
        assert_eq!((asked.get(), offered.get()), (3, 3));
    }

    /// The app that ran is gone while this start waited (it was closed just then, or
    /// it failed): the mark is this start's, and it runs. (Its files were offered
    /// each time it looked, and once more with the mark in hand.)
    #[test]
    fn a_start_runs_once_the_app_before_it_is_gone() {
        let (asked, offered) = (Cell::new(0), Cell::new(0));
        let start = settle(
            looks(&[Holder::Another, Holder::Another, Holder::This], &asked),
            || {
                offered.set(offered.get() + 1);
                Offer::NotYet
            },
            || false,
        );
        assert_eq!(start, Start::Run);
        assert_eq!((asked.get(), offered.get()), (3, 3));
    }

    /// Where the system gives no mark and says nothing of one, a start does what
    /// starts did before there was a mark: its files go to an app whose window
    /// takes them, and without one it runs (an app that cannot start at all helps
    /// nobody). The same with the mark in hand, beside a window that does not take
    /// them.
    #[test]
    fn where_the_system_cannot_say_a_start_goes_by_the_window_alone() {
        for seen in [[Holder::Unknown], [Holder::This]] {
            for (offer, start) in [
                (Offer::Taken, Start::Leave),
                (Offer::NotYet, Start::Run),
                (Offer::Refused, Start::Run),
            ] {
                let asked = Cell::new(0);
                assert_eq!(settle(looks(&seen, &asked), || offer, || false), start);
                assert_eq!(asked.get(), 1);
            }
        }
    }

    fn arguments(path: &str, folder: bool) -> Option<String> {
        explorer_arguments(Path::new(path), folder)
            .map(|arguments| arguments.to_string_lossy().into_owned())
    }

    /// Explorer reads its command line itself and splits it at commas: a folder is
    /// named in quotation marks whether or not its name has a space in it.
    #[test]
    fn a_folder_with_a_comma_in_its_name_is_named_in_quotation_marks() {
        assert_eq!(
            arguments(r"D:\Music\Bach,J.S", true).as_deref(),
            Some(r#""D:\Music\Bach,J.S""#)
        );
        assert_eq!(
            arguments(r"D:\My Music\Bach, J.S", true).as_deref(),
            Some(r#""D:\My Music\Bach, J.S""#)
        );
        assert_eq!(
            arguments(r"D:\Music", true).as_deref(),
            Some(r#""D:\Music""#)
        );
        assert_eq!(arguments(r"D:\", true).as_deref(), Some(r#""D:\""#));
        assert_eq!(
            arguments(r"\\nas\음악\모음,하나", true).as_deref(),
            Some(r#""\\nas\음악\모음,하나""#)
        );
    }

    /// A file is selected in its folder, named the same way.
    #[test]
    fn a_file_is_selected_by_its_path_in_quotation_marks() {
        assert_eq!(
            arguments(r"D:\Music\a,b\01 Song.flac", false).as_deref(),
            Some(r#"/select,"D:\Music\a,b\01 Song.flac""#)
        );
    }

    /// Windows has no file with a quotation mark in its name, and Explorer would read
    /// what stands behind the mark as words of its own (another path to open): nothing
    /// is said to it of such a path, nor of none.
    #[test]
    fn a_path_that_names_nothing_on_windows_is_not_handed_to_explorer() {
        assert_eq!(
            arguments(r#"D:\Music\a" "C:\Windows\System32\calc.exe"#, false),
            None
        );
        assert_eq!(arguments(r#"D:\Music" /e,C:\"#, true), None);
        assert_eq!(arguments("", true), None);
        assert_eq!(arguments("", false), None);
    }
}
