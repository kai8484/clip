//! Share button state shared by the gallery cards and the player header.
//!
//! The label and the action it stands for live here so the two views can never disagree about
//! what "Share link" does or when the button is disabled.

use std::time::Duration;

/// How long a copy keeps showing its "copied" label.
pub const COPIED_FEEDBACK: Duration = Duration::from_millis(1800);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ShareAction {
    Busy,
    CopyFile,
    CopyLink,
    ShareLink,
}

/// Label, action and disabled flag of a clip's share button.
pub fn share_spec(
    uploading: bool,
    share_configured: bool,
    copied_recently: bool,
    uploaded: bool,
) -> (&'static str, ShareAction, bool) {
    if uploading {
        return ("Uploading…", ShareAction::Busy, true);
    }
    if !share_configured {
        return ("Copy file", ShareAction::CopyFile, false);
    }
    if uploaded && copied_recently {
        return ("Link copied", ShareAction::CopyLink, false);
    }
    if uploaded {
        return ("Copy link", ShareAction::CopyLink, false);
    }
    ("Share link", ShareAction::ShareLink, false)
}
