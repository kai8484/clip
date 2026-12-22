use crate::{
    shell::{label, ShellView},
    theme::*,
    widgets::{self, sized_button, Button::*, ButtonSize::Modal},
};
use clip::{
    app::clips::ClipEntry,
    share::{PurgeScope, RevokeClips},
};
use rune::{col, el, row, Color as C, El, TextEdit, Tx};

pub struct RenameModal {
    path: String,
    ext: String,
    edit: TextEdit,
}
pub struct ConfirmModal {
    action: ConfirmAction,
    checked: bool,
}
#[derive(Clone)]
pub enum ConfirmAction {
    Delete {
        paths: Vec<String>,
        /// How many of them have a live share link.
        shared: usize,
    },
    Quit,
    // The trimmer supplies its export callback, including the chosen range.
    ReplaceOriginal(fn(&mut ShellView)),
    Revoke {
        id: String,
        friend: String,
        has_clips: bool,
    },
    Purge(PurgeScope),
}
enum Body {
    Rename(Box<RenameModal>),
    Confirm(ConfirmModal),
}
pub struct Dialog {
    body: Body,
    error: Option<String>,
    busy: bool,
}
impl Dialog {
    pub fn render(&self) -> El {
        let mut panel = col()
            .w(400.)
            .border(1., rgba(BORDER))
            .padding(16.)
            .gap(12.)
            .radius(8.)
            .fill(C::srgb(SURFACE))
            .on_press(|_: &mut ShellView| {});
        let (action, kind) = match &self.body {
            Body::Rename(m) => {
                let input = widgets::single_line_input(
                    rune::text_input(&m.edit, style(FS_MD))
                        .key("rename-input")
                        .placeholder("Clip name", C::srgb(MUTED)),
                )
                .grow(1.)
                .h(32.)
                .on_edit_opt(|s: &mut ShellView| match &mut s.dialog.as_mut()?.body {
                    Body::Rename(m) => Some(&mut m.edit),
                    _ => None,
                })
                .on_submit(|s: &mut ShellView, _| s.submit());
                let mut field = row().w_full().gap(6.).center_y().child(input);
                if !m.ext.is_empty() {
                    field = field.child(widgets::badge(&format!(".{}", m.ext), MUTED))
                }
                panel = panel
                    .child(label("Rename clip").font(style(FS_TITLE)))
                    .child(field);
                ("Save", Primary)
            }
            Body::Confirm(m) => {
                let (title, body, action) = match &m.action {
                    ConfirmAction::Delete { paths, .. } => {
                        if paths.len() == 1 {
                            let name = std::path::Path::new(&paths[0])
                                .file_name().unwrap_or_default().to_string_lossy();
                            let message = "It goes to the Windows Recycle Bin. If you change your mind, you can restore it from there.";
                            ("Delete this clip?", format!("{name}\n\n{message}"), "Delete")
                        } else {
                            let message = "They go to the Windows Recycle Bin. If you change your mind, you can restore them from there.";
                            ("Delete selected clips?", format!("{} clips\n\n{message}", paths.len()), "Delete")
                        }
                    }
                    ConfirmAction::Quit => (
                        "Quit clip?",
                        concat!(
                            "Recording stops and this window closes. Anything you haven't saved as a clip yet is lost.\n\n",
                            "If you only want to close the window, use the X: clip keeps recording in the background."
                        ).into(),
                        "Exit",
                    ),
                    ConfirmAction::ReplaceOriginal(_) => (
                        "Replace the original clip?",
                        "The trimmed version overwrites the clip file in place. This can't be undone.\n\nUse \"Save copy\" instead to keep both versions.".into(),
                        "Replace",
                    ),
                    ConfirmAction::Revoke { friend, .. } => (
                        "Revoke invite?",
                        format!("{friend} will lose upload access."),
                        "Revoke",
                    ),
                    ConfirmAction::Purge(scope) => {
                        let (title, body, action) = match scope {
                            PurgeScope::Mine => (
                                "Delete my clips in R2?",
                                "Your clips are deleted from R2 and their cached share links stop working. Your friends' clips stay untouched.",
                                "Delete mine",
                            ),
                            PurgeScope::All => (
                                "Delete everybody's clips in R2?",
                                "Every clip in your Cloudflare R2 bucket is deleted — including clips your friends uploaded — and the cached share links stop working.",
                                "Delete everybody's",
                            ),
                        };
                        let local = "The .mp4 files in your clips folder on this PC are not touched.";
                        (title, format!("{body}\n\n{local}"), action)
                    }
                };
                panel = panel
                    .child(label(title).font(style(FS_TITLE)))
                    .child(label(body).w_full().wrap().color(C::srgb(MUTED)));
                let option = match m.action {
                    ConfirmAction::Revoke {
                        has_clips: true, ..
                    } => Some("Also delete this friend’s clips"),
                    ConfirmAction::Delete { shared: 1, .. } => {
                        Some("Also delete the shared copy online. Its link stops working")
                    }
                    ConfirmAction::Delete { shared: 2.., .. } => {
                        Some("Also delete the shared copies online. Their links stop working")
                    }
                    _ => None,
                };
                if let Some(option) = option {
                    panel = panel.child(
                        row()
                            .gap(8.)
                            .center_y()
                            .child(widgets::checkbox(m.checked, |s: &mut ShellView, on| {
                                if let Some(Dialog {
                                    body: Body::Confirm(m),
                                    busy: false,
                                    ..
                                }) = &mut s.dialog
                                {
                                    m.checked = on
                                }
                            }))
                            .child(label(option)),
                    )
                }
                (action, SolidDanger)
            }
        };
        if let Some(e) = &self.error {
            panel = panel.child(label(e).color(C::srgb(DANGER)))
        }
        panel = panel.child(if self.busy {
            label("Working…")
        } else {
            row()
                .w_full()
                .gap(8.)
                .child(el().grow(1.))
                .child(sized_button(
                    "Cancel",
                    Secondary,
                    Modal,
                    false,
                    ShellView::cancel_dialog,
                ))
                .child(sized_button(action, kind, Modal, false, ShellView::submit))
        });
        col()
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .center()
            .fill(C::srgb(0).alpha(0.62))
            .on_press(ShellView::cancel_dialog)
            .child(panel)
    }
}
impl ShellView {
    pub fn rename(&mut self, c: ClipEntry, tx: &mut Tx) {
        let mut edit = TextEdit::new(c.stem);
        edit.set_max_len(Some(120));
        edit.set_selection(0, edit.text.len());
        self.dialog = Some(Dialog {
            body: Body::Rename(Box::new(RenameModal {
                path: c.path,
                ext: c.ext,
                edit,
            })),
            busy: false,
            error: None,
        });
        tx.focus("rename-input", false);
    }
    pub fn confirm(&mut self, action: ConfirmAction) {
        // A deleted clip must not stay public by accident, not even when its upload finishes while
        // this dialog is open. Deleting a friend's clips is opt-in.
        let checked = matches!(action, ConfirmAction::Delete { .. });
        self.dialog = Some(Dialog {
            body: Body::Confirm(ConfirmModal { action, checked }),
            busy: false,
            error: None,
        })
    }
    pub fn cancel_dialog(&mut self) {
        if self.dialog.as_ref().is_some_and(|d| !d.busy) {
            self.dialog = None
        }
    }
    pub fn submit(&mut self) {
        let Some(d) = &mut self.dialog else { return };
        if d.busy {
            return;
        }
        d.busy = true;
        match &d.body {
            Body::Rename(m) => {
                let name = m.edit.text.trim().to_owned();
                if name.is_empty() || name.chars().count() > 120 {
                    d.busy = false;
                    d.error = Some("Enter a name between 1 and 120 characters.".into());
                    return;
                }
                let path = m.path.clone();
                let scrub_builder = self.scrub_builder.clone();
                self.background(
                    move |c| {
                        let _pause = scrub_builder.map(crate::shell::ScrubPause::new);
                        c.rename_clip(&path, &name).map(|_| ())
                    },
                    Self::finish_dialog,
                )
            }
            Body::Confirm(m) => {
                let checked = m.checked;
                match m.action.clone() {
                    ConfirmAction::Quit => {
                        if let Some(c) = &self.core {
                            c.begin_exit();
                            c.shutdown_core()
                        } else {
                            self.dialog = None
                        }
                    }
                    ConfirmAction::ReplaceOriginal(export) => {
                        self.dialog = None;
                        export(self)
                    }
                    ConfirmAction::Delete { paths, .. } => self.background(
                        {
                            let scrub_builder = self.scrub_builder.clone();
                            move |c| {
                                let _pause = scrub_builder.map(crate::shell::ScrubPause::new);
                                c.delete_clips(paths, checked)
                            }
                        },
                        |s, r| {
                            s.dialog = None;
                            s.clips.clear();
                            s.refresh();
                            if let Some(f) = r.failed.first() {
                                s.error = Some(format!(
                                    "{} deletion(s) failed. {}",
                                    r.failed.len(),
                                    f.error
                                ))
                            }
                        },
                    ),
                    ConfirmAction::Revoke { id, .. } => self.background(
                        move |c| {
                            c.revoke_r2_invite(&id, RevokeClips::from(checked))
                                .map(|_| ())
                        },
                        Self::finish_cloud_dialog,
                    ),
                    ConfirmAction::Purge(scope) => self.background(
                        move |c| c.delete_all_r2_clips(scope).map(|_| ()),
                        Self::finish_cloud_dialog,
                    ),
                }
            }
        }
    }
    fn finish_cloud_dialog(&mut self, result: Result<(), String>) {
        if result.is_ok() {
            self.refresh_cloud(true)
        }
        self.finish_dialog(result)
    }
    fn finish_dialog(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.dialog = None;
                self.clips.clear();

                self.refresh()
            }
            Err(e) => {
                if let Some(d) = &mut self.dialog {
                    d.error = Some(e);
                    d.busy = false
                }
            }
        }
    }
}
