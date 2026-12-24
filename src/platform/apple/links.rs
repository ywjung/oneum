//! What a Mac and an iPhone decide about the links to folders outside the app's own
//! (`linked-folders.json`, see `files` of each) without asking the system.

/// Whether the link kept for `path` is still to be reached in this run: until the
/// system has given the right to read what it leads to. `reached` are the links that
/// were asked for so far, as they are spelled in the list, each with whether it did.
pub fn still_to_reach<'a>(path: &str, reached: impl IntoIterator<Item = (&'a str, bool)>) -> bool {
    !reached.into_iter().any(|(at, given)| given && at == path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder whose right the system did not give when the app started is asked for
    /// again when the folders are read again. (It counted as reached, and stayed
    /// unread until the app was started anew.)
    #[test]
    fn a_link_reached_without_the_right_is_still_to_be_reached() {
        let reached = [("/Volumes/x", true), ("/Volumes/y", false)];
        assert!(!still_to_reach("/Volumes/x", reached));
        assert!(still_to_reach("/Volumes/y", reached));
        assert!(still_to_reach("/Volumes/z", reached));
        // Once it was given, it was.
        let both = [("/Volumes/y", false), ("/Volumes/y", true)];
        assert!(!still_to_reach("/Volumes/y", both));
    }
}
