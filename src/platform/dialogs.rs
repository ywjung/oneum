//! The file dialogs of macOS and Windows (through `rfd`). They block until the user has
//! chosen, so `done` is called before `pick` returns.
use super::{PickKind, PickRequest};
use std::path::{Path, PathBuf};

/// Shows the dialog `request` describes and hands what was chosen to `done`. Nothing
/// chosen (the dialog was cancelled): `done` is not called. Main thread only.
pub fn pick(request: PickRequest, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    let mut dialog = rfd::FileDialog::new();
    if !request.title.is_empty() {
        dialog = dialog.set_title(&request.title);
    }
    for (name, extensions) in &request.filters {
        dialog = dialog.add_filter(name, extensions);
    }
    let picked = match request.kind {
        PickKind::Folder | PickKind::FolderInPlace => {
            dialog.pick_folder().map(|folder| vec![folder])
        }
        PickKind::Files => dialog.pick_files(),
        PickKind::File => dialog.pick_file().map(|file| vec![file]),
        PickKind::SaveAs(name) => dialog
            .set_file_name(offered_name(&name, cfg!(windows)))
            .save_file()
            .map(|file| vec![file]),
    };
    if let Some(paths) = picked.filter(|paths| !paths.is_empty()) {
        done(paths);
    }
}

/// The longest name a save dialog is offered, in bytes. A folder of a Mac takes 255 of
/// them in a name and one of Windows 255 UTF-16 units (never more than the bytes); the
/// rest is room for what the user adds.
const OFFERED_NAME_MAX: usize = 240;

/// The name a save dialog is offered for a file that is to be called `name` (a
/// playlist's own name with the kind of file behind it): `name` without what the
/// system does not take in the name of a file. Offered as it is, a name with a slash
/// in it is read as a path, on Windows one with `*` or `?` as a pattern to show files
/// by and one like `CON` as a device: the dialog then does not save, and the user is
/// left to find out what is wrong with a name that was not theirs to choose.
///
/// `windows`: by the rules of Windows rather than those of a Mac (told, so that both
/// are tested on every system).
fn offered_name(name: &str, windows: bool) -> String {
    let unfit = |c: char| {
        c.is_control()
            || matches!(c, '/' | ':')
            || (windows && matches!(c, '\\' | '*' | '?' | '"' | '<' | '>' | '|'))
    };
    let cleaned: String = name
        .chars()
        .map(|c| if unfit(c) { '-' } else { c })
        .collect();
    // The kind of file is what stands behind the last dot, where that is a kind: a
    // few characters without a space ("Vol. 2" has none).
    let (stem, kind) = match cleaned.rsplit_once('.') {
        Some((stem, kind)) if kind.len() <= 16 && !kind.contains(' ') => (stem, kind),
        _ => (cleaned.as_str(), ""),
    };
    // No spaces around it and no dot in front (a Mac hides such a file).
    let mut stem = stem.trim().trim_start_matches('.').trim_start();
    // Windows drops dots and spaces at the end of a name without a word.
    if windows && kind.is_empty() {
        stem = stem.trim_end_matches(['.', ' ']);
    }
    if stem.is_empty() {
        stem = "OnEum";
    }
    // Cut where a letter ends, the kind kept.
    let mut end = stem
        .len()
        .min(OFFERED_NAME_MAX.saturating_sub(kind.len() + 1));
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let stem = stem.get(..end).unwrap_or(stem).trim_end();

    let mut offered = String::with_capacity(stem.len() + kind.len() + 2);
    // A device's name is one whatever stands behind its first dot.
    let before_dot = stem.split('.').next().unwrap_or(stem).trim_end();
    if windows && is_device_name(before_dot) {
        offered.push('_');
    }
    offered.push_str(stem);
    if !kind.is_empty() {
        offered.push('.');
        offered.push_str(kind);
    }
    offered
}

/// Whether Windows keeps `name` for one of its devices (`CON`, `NUL`, `COM1` …): a
/// file cannot be called so.
fn is_device_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|port| {
            upper.strip_prefix(port).is_some_and(|number| {
                let mut digits = number.chars();
                matches!(
                    (digits.next(), digits.next()),
                    (Some('0'..='9' | '¹' | '²' | '³'), None)
                )
            })
        })
}

/// A file written for the user (`PickKind::SaveAs`) is where they asked for it already.
pub fn hand_out(_file: &Path, done: impl FnOnce(super::HandedOut) + Send + 'static) {
    done(super::HandedOut::Kept);
}

/// Folders outside the app's reach that were linked on an earlier run (a phone's way of
/// using a folder where it is): none on a desk, where every folder can be read.
pub fn restore_linked_folders(
    _data_dir: &std::path::Path,
) -> Vec<(std::path::PathBuf, Option<std::path::PathBuf>)> {
    Vec::new()
}

/// The sample music that comes with the app: only the iPhone app has it (see
/// `platform::ios::files::sample_music`).
pub fn sample_music() -> Option<std::path::PathBuf> {
    None
}

pub fn add_sample_music(_name: &str) -> std::io::Result<std::path::PathBuf> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no sample music here",
    ))
}

/// Whether music folders can be read at all: always on a desk. (Android needs the right to
/// music and audio, which the system asks for.)
pub fn has_storage_access() -> bool {
    true
}

pub fn ask_storage_access() {}

/// All of shared storage: an Android phone's (see `platform::android::files`).
pub fn has_all_files_access() -> bool {
    true
}

/// (There is no such right to offer but on Android.)
pub fn offers_all_files_access() -> bool {
    false
}

pub fn ask_all_files_access() {}

/// Tries again to reach linked folders that could not be reached: nothing to do on a
/// desk.
pub fn reach_linked_folders() -> Vec<(std::path::PathBuf, std::path::PathBuf)> {
    Vec::new()
}

/// Forgets the right to read a linked folder (see [`restore_linked_folders`]).
pub fn forget_linked_folder(_folder: &std::path::Path) {}

/// Folders linked for this run only: an iPhone's (a desk reads folders where they are).
pub fn links_not_kept() -> usize {
    0
}

pub fn keep_links_again() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::offered_name;

    /// A playlist is called what its owner likes; the file it is saved to is offered
    /// a name the system takes. A name with a slash in it is read as a path, and
    /// what a Mac shows as hidden or refuses is not offered either.
    #[test]
    fn a_save_dialog_is_offered_a_name_the_system_takes() {
        for windows in [false, true] {
            // What is fit stays as it is, spaces and dots and other scripts with it.
            for fit in ["Vol. 2 (Live).m3u8", "밤에 듣는 노래.m3u8", "OnEum-log.txt"] {
                assert_eq!(offered_name(fit, windows), fit);
            }
            assert_eq!(
                offered_name("AC/DC: Best.m3u8", windows),
                "AC-DC- Best.m3u8"
            );
            assert_eq!(
                offered_name("line\nbreak\t.m3u8", windows),
                "line-break-.m3u8"
            );
            // Not hidden, and not without a name.
            assert_eq!(offered_name(".hidden.m3u8", windows), "hidden.m3u8");
            assert_eq!(offered_name(" . .m3u8", windows), "OnEum.m3u8");
            assert_eq!(offered_name("", windows), "OnEum");
            assert_eq!(offered_name("  spaced  .m3u8", windows), "spaced.m3u8");
            assert_eq!(offered_name("Mix..m3u8", windows), "Mix..m3u8");
            assert_eq!(offered_name("ends with a dot.", windows), "ends with a dot");
        }
    }

    /// Windows reads `*` and `?` in the name as a pattern to show files by, takes no
    /// `\ : " < > |` in a name, and keeps the names of its devices to itself whatever
    /// stands behind them.
    #[test]
    fn on_windows_a_name_is_no_pattern_no_path_and_no_device() {
        let name = "What? <Why> \"Now\" a|b \\ *.m3u8";
        assert_eq!(offered_name(name, true), "What- -Why- -Now- a-b - -.m3u8");
        // A Mac takes all of these: only the colon and the slash are not for it.
        assert_eq!(offered_name(name, false), name);
        for device in ["CON", "nul", "Aux", "PRN", "COM1", "lpt9", "COM0", "LPT²"] {
            let named = format!("{device}.m3u8");
            assert_eq!(offered_name(&named, true), format!("_{named}"));
            assert_eq!(offered_name(&named, false), named);
        }
        // (Whatever stands behind the first dot, and spaces before it.)
        assert_eq!(offered_name("con .tar.m3u8", true), "_con .tar.m3u8");
        assert_eq!(offered_name("NUL", true), "_NUL");
        // Names that only begin like a device's are names like any other.
        for fine in ["CONCERT.m3u8", "COM10.m3u8", "LPT.m3u8", "Console.m3u8"] {
            assert_eq!(offered_name(fine, true), fine);
        }
    }

    /// A name longer than a folder takes is cut where a letter ends, and keeps its
    /// kind.
    #[test]
    fn a_name_too_long_for_a_folder_is_cut_before_its_kind() {
        for windows in [false, true] {
            let long = format!("{}.m3u8", "노래".repeat(200));
            let offered = offered_name(&long, windows);
            assert!(offered.len() <= 240, "{} bytes", offered.len());
            assert!(offered.len() > 200, "{} bytes", offered.len());
            let stem = offered.strip_suffix(".m3u8").expect("its kind is kept");
            assert!(long.starts_with(stem), "cut inside a letter: {stem}");
        }
    }
}
