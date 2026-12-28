//! What the system's own backup of the device takes along. On an iPhone everything in the
//! app's container goes into the backup of the phone (iCloud, a computer), except what
//! is marked: copies of what is in it anyway, and music that can be fetched again, would
//! only fill the listener's storage there. (The Android app takes no part in the
//! system's backup, and on a desk what is backed up is the listener's affair.)
use std::path::Path;

/// Leaves a file or a folder with all that is in it out of the backup of the device.
#[cfg(target_os = "ios")]
pub fn leave_out(path: &Path) {
    use objc2_foundation::{NSNumber, NSString, NSURL, NSURLIsExcludedFromBackupKey};
    let Some(text) = path.to_str() else {
        return;
    };
    let url = NSURL::fileURLWithPath(&NSString::from_str(text));
    let yes = NSNumber::new_bool(true);
    // SAFETY: the key is a constant of the framework, and a number is what it takes.
    let marked =
        unsafe { url.setResourceValue_forKey_error(Some(&yes), NSURLIsExcludedFromBackupKey) };
    if let Err(error) = marked {
        tracing::warn!(
            code = error.code(),
            "a folder could not be left out of the device's backup"
        );
    }
}

#[cfg(not(target_os = "ios"))]
pub fn leave_out(_path: &Path) {}
