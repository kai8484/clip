//! Modal dialogs: clip rename and a generic confirm prompt.
//!
//! Each modal is its own entity so its inputs, busy state and errors stay local; results travel
//! back to the shell as events (`EventEmitter`), which keeps `shell.rs` free of dialog plumbing.

use gpui::prelude::*;

use gpui::{
    div, px, rgb, rgba, Context, Div, EventEmitter, FocusHandle, IntoElement, KeyDownEvent, Render,
    SharedString, Window,
};

use clip::app::clips::ClipEntry;
use clip::app::runtime::SharedApp;

use crate::theme::{
    BORDER, CONTROL, FS_MD, FS_SM, FS_TITLE, MUTED, OVERLAY, RADIUS, SURFACE, TEXT,
};
use crate::widgets::{
    button, checkbox, error_text, spawn_bg, ButtonSize, ButtonVariant, Check, TextField,
};

// ---- shared chrome ------------------------------------------------------------------------

/// Full-window scrim; swallows clicks so the page underneath stays inert.
pub fn scrim(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(OVERLAY))
        .occlude()
}

pub fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .w(px(400.0))
        .gap_3()
        .p_4()
        .rounded(px(8.0))
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgba(BORDER))
}

pub fn card_header(title: impl Into<SharedString>, subtitle: Option<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(FS_TITLE))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(TEXT))
                .child(title.into()),
        )
        .children(subtitle.map(|subtitle| {
            div()
                .text_size(px(FS_SM))
                .line_height(gpui::relative(1.35))
                .text_color(rgb(MUTED))
                .child(subtitle)
        }))
}

pub fn card_footer() -> Div {
    div()
        .flex()
        .items_center()
        .justify_end()
        .gap_2()
        .flex_shrink_0()
        .pt_1()
}

fn extension_badge(text: SharedString) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .h(px(28.0))
        .px_2()
        .rounded(px(RADIUS))
        .bg(rgb(CONTROL))
        .border_1()
        .border_color(rgba(BORDER))
        .text_size(px(FS_SM))
        .text_color(rgb(MUTED))
        .child(text)
}

// ---- rename -------------------------------------------------------------------------------

pub enum RenameEvent {
    Saved(Box<ClipEntry>),
    Cancelled,
}

pub struct RenameModal {
    core: SharedApp,
    path: String,
    file_name: String,
    ext: String,
    name: gpui::Entity<TextField>,
    error: Option<SharedString>,
    busy: bool,
    focus: FocusHandle,
}

impl EventEmitter<RenameEvent> for RenameModal {}

impl RenameModal {
    pub fn new(core: &SharedApp, clip: &ClipEntry, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| {
            let mut field = TextField::new("Clip name", cx).with_id("rename-clip");
            field.set_value(&clip.stem);
            field.set_max_len(120);
            field.select_all();
            field
        });
        Self {
            core: core.clone(),
            path: clip.path.clone(),
            file_name: clip.file_name.clone(),
            ext: clip.ext.clone(),
            name,
            error: None,
            busy: false,
            focus: cx.focus_handle(),
        }
    }

    /// The field the shell focuses once the modal is on screen.
    pub fn field(&self) -> &gpui::Entity<TextField> {
        &self.name
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.error = Some("Enter a clip name.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();

        let core = self.core.clone();
        let path = self.path.clone();
        spawn_bg(
            cx,
            move || core.rename_clip(&path, &name),
            |this, result, cx| {
                this.busy = false;
                match result {
                    Ok(entry) => cx.emit(RenameEvent::Saved(Box::new(entry))),
                    Err(e) => {
                        this.error = Some(SharedString::from(e));
                        cx.notify();
                    }
                }
            },
        );
    }
}

impl Render for RenameModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy;
        let cancel = button(
            "btn-rename-cancel",
            "Cancel",
            ButtonVariant::Secondary,
            ButtonSize::Modal,
            false,
            cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                cx.emit(RenameEvent::Cancelled);
            }),
        );
        let save = button(
            "btn-rename-save",
            "Save",
            ButtonVariant::Primary,
            ButtonSize::Modal,
            busy,
            cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.submit(window, cx);
            }),
        );
        let badge = if self.ext.is_empty() {
            None
        } else {
            Some(extension_badge(SharedString::from(format!(
                ".{}",
                self.ext
            ))))
        };

        scrim("modal-rename")
            .child(
                card()
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        match event.keystroke.key.as_str() {
                            "escape" => cx.emit(RenameEvent::Cancelled),
                            "enter" => this.submit(window, cx),
                            _ => {}
                        }
                    }))
                    .child(card_header(
                        "Rename clip",
                        Some(SharedString::from(self.file_name.clone())),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .w_full()
                            .child(self.name.clone())
                            .children(badge),
                    )
                    .child(error_text(self.error.clone()))
                    .child(card_footer().child(cancel).child(save)),
            )
            .into_any_element()
    }
}

// ---- confirm ------------------------------------------------------------------------------

#[derive(Clone)]
pub struct ConfirmSpec {
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    /// Separate paragraphs; each entry renders as its own line block.
    pub body: Vec<SharedString>,
    /// Optional checkbox: label plus its default state.
    pub checkbox: Option<(SharedString, bool)>,
    pub confirm_label: SharedString,
}

impl ConfirmSpec {
    pub fn new(title: impl Into<SharedString>, confirm_label: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            body: Vec::new(),
            checkbox: None,
            confirm_label: confirm_label.into(),
        }
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub fn body(mut self, body: impl Into<SharedString>) -> Self {
        self.body.push(body.into());
        self
    }

    pub fn checkbox(mut self, label: impl Into<SharedString>, checked: bool) -> Self {
        self.checkbox = Some((label.into(), checked));
        self
    }
}

pub enum ConfirmEvent {
    Confirmed { checked: bool },
    Cancelled,
}

pub struct ConfirmModal {
    spec: ConfirmSpec,
    checked: bool,
    focus: FocusHandle,
}

impl EventEmitter<ConfirmEvent> for ConfirmModal {}

impl ConfirmModal {
    pub fn new(spec: ConfirmSpec, cx: &mut Context<Self>) -> Self {
        let checked = spec
            .checkbox
            .as_ref()
            .is_some_and(|(_, checked)| *checked);
        Self {
            spec,
            checked,
            focus: cx.focus_handle(),
        }
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }
}

impl Render for ConfirmModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cancel = button(
            "btn-confirm-cancel",
            "Cancel",
            ButtonVariant::Secondary,
            ButtonSize::Modal,
            false,
            cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                cx.emit(ConfirmEvent::Cancelled);
            }),
        );
        let checked = self.checked;
        let confirm = button(
            "btn-confirm-confirm",
            self.spec.confirm_label.clone(),
            ButtonVariant::DangerSolid,
            ButtonSize::Modal,
            false,
            cx.listener(move |_, _: &gpui::ClickEvent, _, cx| {
                cx.emit(ConfirmEvent::Confirmed { checked });
            }),
        );

        let body = self.spec.body.iter().fold(
            div().flex().flex_col().gap_2().flex_shrink_0(),
            |el, line| {
                el.child(
                    div()
                        .text_size(px(FS_MD))
                        .line_height(gpui::relative(1.45))
                        .text_color(rgb(MUTED))
                        .child(line.clone()),
                )
            },
        );

        let checkbox = self.spec.checkbox.as_ref().map(|(label, _)| {
            let label = label.clone();
            checkbox(
                "chk-confirm-extra",
                Check::enabled(self.checked),
                label,
                cx.processor(|this, value: bool, _, cx| {
                    this.checked = value;
                    cx.notify();
                }),
            )
        });

        scrim("modal-confirm")
            .child(
                card()
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        match event.keystroke.key.as_str() {
                            "escape" => {
                                cx.emit(ConfirmEvent::Cancelled);
                                // The shell keeps routing keys after this card closes (its window
                                // root is an ancestor): a consumed `Esc` must not leak through.
                                cx.stop_propagation();
                            }
                            "enter" => {
                                cx.emit(ConfirmEvent::Confirmed {
                                    checked: this.checked,
                                });
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }))
                    .child(card_header(
                        self.spec.title.clone(),
                        self.spec.subtitle.clone(),
                    ))
                    .when(!self.spec.body.is_empty(), |el| el.child(body))
                    .children(checkbox)
                    .child(card_footer().child(cancel).child(confirm)),
            )
            .into_any_element()
    }
}
