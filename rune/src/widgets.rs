use crate::{icons::Icon, theme::*};
use rune::{col, el, row, text, Align, Color, El, TextEdit};
use std::rc::Rc;
use Color as C;

pub fn card() -> El {
    row()
        .w_full()
        .min_h(46.)
        .center_y()
        .gap(GAP)
        .px(10.)
        .py(6.)
        .radius(RADIUS)
        .fill(C::srgb(SURFACE))
        .border(1., rgba(BORDER))
}

pub fn card_label(value: impl Into<String>) -> El {
    text(value.into())
        .font(weighted(FS_MD, 500.))
        .color(C::srgb(TEXT))
}
pub fn card_subtitle(value: impl Into<String>) -> El {
    text(value.into()).font(style(FS_SM)).color(C::srgb(MUTED))
}
pub enum Button {
    Primary,
    Secondary,
    Ghost,
    DestructiveGhost,
    SolidDanger,
}
pub enum ButtonSize {
    Regular,
    Toolbar,
    Modal,
    Xs,
}
pub fn button<S: 'static>(label: &str, kind: Button, press: impl Fn(&mut S) + 'static) -> El {
    sized_button(label, kind, ButtonSize::Regular, false, press)
}
pub fn sized_button<S: 'static>(
    label: &str,
    kind: Button,
    size: ButtonSize,
    disabled: bool,
    press: impl Fn(&mut S) + 'static,
) -> El {
    let (h, pad, font) = match size {
        ButtonSize::Regular => (30., 12., FS_MD),
        ButtonSize::Toolbar => (22., 9., FS_SM),
        ButtonSize::Modal => (32., 14., FS_MD),
        ButtonSize::Xs => (24., 10., FS_SM),
    };
    let (fill, hover, fg) = match kind {
        Button::Primary => (C::srgb(ACCENT), C::srgb(ACCENT_HOVER), BG),
        Button::Secondary => (C::srgb(CONTROL), C::srgb(CONTROL_HOVER), TEXT),
        Button::Ghost => (C::TRANSPARENT, C::srgb(CONTROL_HOVER), MUTED),
        Button::DestructiveGhost => (C::TRANSPARENT, rgba(DANGER_HOVER), DANGER),
        Button::SolidDanger => (C::srgb(DANGER), C::srgb(DANGER_SOLID_HOVER), ON_DANGER),
    };
    let mut b = row()
        .role("button")
        .center()
        .px(pad)
        .h(h)
        .radius(RADIUS)
        .fill(fill)
        .child(
            text(label.to_owned())
                .font(weighted(font, 500.))
                .color(C::srgb(fg)),
        );
    if matches!(kind, Button::Secondary) {
        b = b.border(1., rgba(BORDER))
    }
    if disabled {
        b.disabled(true)
            .cursor(rune::Cursor::NotAllowed)
            .opacity(0.45)
    } else {
        b.cursor(rune::Cursor::Pointer)
            .hover_fill(hover)
            .on_press(press)
    }
}

pub fn toggle_switch<S: 'static>(
    on: bool,
    small: bool,
    change: impl Fn(&mut S, bool) + 'static,
) -> El {
    switch(on, small, false, change)
}
pub fn switch<S: 'static>(
    on: bool,
    small: bool,
    disabled: bool,
    change: impl Fn(&mut S, bool) + 'static,
) -> El {
    let (w, h) = if small { (34., 18.) } else { (40., 22.) };
    let thumb = el()
        .size(h - 4., h - 4.)
        .radius(h)
        .fill(C::srgb(if on { BG } else { MUTED }));
    let mut track = row()
        .role("switch")
        .size(w, h)
        .px(2.)
        .center_y()
        .radius(h)
        .fill(C::srgb(if on { ACCENT } else { CONTROL }));
    track = if disabled {
        track
            .disabled(true)
            .cursor(rune::Cursor::NotAllowed)
            .opacity(0.45)
    } else {
        track
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut S| change(s, !on))
    };
    if on {
        track = track.child(el().w(w - h))
    }
    track.child(thumb)
}

pub fn checkbox<S: 'static>(on: bool, change: impl Fn(&mut S, bool) + 'static) -> El {
    let b = el()
        .role("checkbox")
        .cursor(rune::Cursor::Pointer)
        .size(16., 16.)
        .center()
        .radius(RADIUS)
        .fill(C::srgb(if on { ACCENT } else { CONTROL }))
        .on_press(move |s: &mut S| change(s, !on));
    if on {
        b.child(Icon::Check.render(12., BG))
    } else {
        b
    }
}

pub fn segmented_control<S: 'static>(
    labels: &[&str],
    selected: usize,
    change: impl Fn(&mut S, usize) + 'static,
) -> El {
    segmented_control_with(labels, selected, |_| true, change)
}

/// `segmented_control` that greys out the options `enabled` rejects.
pub fn segmented_control_with<S: 'static>(
    labels: &[&str],
    selected: usize,
    enabled: impl Fn(usize) -> bool,
    change: impl Fn(&mut S, usize) + 'static,
) -> El {
    let change = Rc::new(change);
    let mut group = row()
        .h(28.)
        .padding(2.)
        .gap(2.)
        .radius(RADIUS)
        .fill(C::srgb(CONTROL));
    for (i, label) in labels.iter().enumerate() {
        let f = change.clone();
        let item = row()
            .role("button")
            .h(24.)
            .px(12.)
            .center()
            .radius(RADIUS)
            .child(
                text(label.to_string())
                    .font(weighted(FS_SM, 500.))
                    .color(C::srgb(if i == selected { TEXT } else { MUTED }))
                    .group_color(C::srgb(TEXT)),
            );
        group = group.child(if i == selected {
            item.fill(C::srgb(CONTROL_HOVER))
        } else if !enabled(i) {
            item.disabled(true)
                .cursor(rune::Cursor::NotAllowed)
                .opacity(0.45)
        } else {
            item.cursor(rune::Cursor::Pointer)
                .hover_group()
                .hover_fill(C::srgb(CONTROL_HOVER))
                .on_press(move |s: &mut S| f(s, i))
        });
    }
    group
}

pub fn meter(width: f32, fraction: f32) -> El {
    row()
        .size(width, 4.)
        .radius(2.)
        .fill(C::srgb(CONTROL))
        .child(
            el().size(width * fraction.clamp(0., 1.), 4.)
                .radius(2.)
                .fill(C::srgb(if fraction >= 0.9 { DANGER } else { ACCENT })),
        )
}

pub fn slider<S: 'static>(
    width: f32,
    fraction: f32,
    disabled: bool,
    change: impl Fn(&mut S, f32) + 'static,
) -> El {
    let rail = slider_rail(width, fraction);
    if disabled {
        return rail
            .disabled(true)
            .cursor(rune::Cursor::NotAllowed)
            .opacity(0.45);
    }
    rail.cursor(rune::Cursor::Pointer)
        .drag_threshold(0.)
        .on_drag(move |s: &mut S, d, _| change(s, ((d.x - 7.) / (d.w - 14.).max(1.)).clamp(0., 1.)))
}

pub fn scrub_slider<S: 'static>(
    width: f32,
    fraction: f32,
    key: &'static str,
    change: impl Fn(&mut S, rune::Phase, f32) + 'static,
) -> El {
    slider_rail(width, fraction)
        .key(key)
        .cursor(rune::Cursor::Pointer)
        .drag_threshold(0.)
        .on_drag(move |s: &mut S, d, _| {
            change(s, d.phase, ((d.x - 7.) / (d.w - 14.).max(1.)).clamp(0., 1.))
        })
}

fn slider_rail(width: f32, fraction: f32) -> El {
    let length = (width - 14.).max(0.);
    let filled = length * fraction.clamp(0., 1.);
    row()
        .role("slider")
        .size(width, 22.)
        .center_y()
        .child(el().size(filled, 5.).radius(2.5).fill(C::srgb(ACCENT)))
        .child(el().size(14., 14.).radius(7.).fill(C::srgb(ACCENT)))
        .child(
            el().size(length - filled, 5.)
                .radius(2.5)
                .fill(C::srgb(CONTROL)),
        )
}

#[derive(Default)]
pub struct DropdownState {
    pub open: bool,
    pub selected: usize,
}

pub fn dropdown<S: 'static>(
    labels: &[&str],
    state: &DropdownState,
    access: fn(&mut S) -> &mut DropdownState,
    change: impl Fn(&mut S, usize) + 'static,
) -> El {
    let mut list = col().gap(2.).fill(C::srgb(POPOVER)).child(button(
        labels.get(state.selected).copied().unwrap_or("Select"),
        Button::Secondary,
        move |s: &mut S| {
            let d = access(s);
            d.open = !d.open
        },
    ));
    if state.open {
        let change = Rc::new(change);
        for (i, label) in labels.iter().enumerate() {
            let f = change.clone();
            list = list.child(
                row()
                    .h(28.)
                    .px(8.)
                    .center_y()
                    .cursor(rune::Cursor::Pointer)
                    .hover_group()
                    .hover_fill(C::srgb(CONTROL_HOVER))
                    .child(
                        text(label.to_string())
                            .font(style(FS_SM))
                            .color(C::srgb(if i == state.selected { TEXT } else { MUTED }))
                            .group_color(C::srgb(TEXT)),
                    )
                    .on_press(move |s: &mut S| {
                        let d = access(s);
                        d.open = false;
                        d.selected = i;
                        f(s, i)
                    }),
            )
        }
    }
    list
}

/// Shared single-line input chrome: fixed-height box with vertically centred text, placeholder,
/// caret and selection (`align_y`), and no focus ring so the resting `BORDER` stays constant.
pub fn single_line_input(e: El) -> El {
    e.single_line()
        .align_y(Align::Center)
        .no_focus_ring()
        .border(1., rgba(BORDER))
        .color(C::srgb(TEXT))
        .fill(C::srgb(CONTROL))
        .px(8.)
        .h(30.)
        .radius(RADIUS)
}

pub fn text_input<S: 'static>(edit: &TextEdit, access: fn(&mut S) -> &mut TextEdit) -> El {
    single_line_input(rune::text_input(edit, style(FS_MD))).on_edit(access)
}

pub fn reveal_button<S: 'static>(shown: bool, press: impl Fn(&mut S) + 'static) -> El {
    row()
        .role("button")
        .cursor(rune::Cursor::Pointer)
        .hover_group()
        .px(8.)
        .center()
        .child(
            text(if shown { "Hide" } else { "Show" })
                .font(weighted(FS_CAP, 500.))
                .color(C::srgb(MUTED))
                .group_color(C::srgb(TEXT)),
        )
        .on_press(press)
}

pub fn tooltip(child: El, label: &str) -> El {
    child.help(label.to_owned())
}

pub fn badge(label: &str, color: u32) -> El {
    row()
        .px(6.)
        .py(3.)
        .radius(RADIUS)
        .fill(C::srgb(color).alpha(0.12))
        .child(
            text(label.to_owned())
                .font(style(FS_CAP))
                .color(C::srgb(color)),
        )
}
