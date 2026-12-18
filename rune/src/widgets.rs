use crate::{icons::Icon, theme::*};
use rune::{col, el, row, text, Color, El, SecretInput, TextEdit};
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
}

pub enum Button {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

pub fn button<S: 'static>(label: &str, kind: Button, press: impl Fn(&mut S) + 'static) -> El {
    let (bg, hover, fg) = match kind {
        Button::Primary => (ACCENT, ACCENT_HOVER, BG),
        Button::Secondary => (CONTROL, CONTROL_HOVER, TEXT),
        Button::Danger => (DANGER, DANGER_SOLID_HOVER, ON_DANGER),
        Button::Ghost => (BG, CONTROL_HOVER, TEXT),
    };
    let fill = C::srgb(bg).alpha(if matches!(kind, Button::Ghost) {
        0.
    } else {
        1.
    });
    row()
        .role("button")
        .center()
        .px(INSET)
        .h(30.)
        .radius(RADIUS)
        .fill(fill)
        .hover_fill(C::srgb(hover))
        .on_press(press)
        .child(text(label.to_owned()).font(style(FS_SM)).color(C::srgb(fg)))
}

pub fn toggle_switch<S: 'static>(
    on: bool,
    small: bool,
    change: impl Fn(&mut S, bool) + 'static,
) -> El {
    let (w, h) = if small { (34., 18.) } else { (40., 22.) };
    let thumb = el()
        .size(h - 4., h - 4.)
        .radius(h)
        .fill(C::srgb(if on { BG } else { TEXT }));
    let mut track = row()
        .role("switch")
        .size(w, h)
        .px(2.)
        .center_y()
        .radius(h)
        .fill(C::srgb(if on { ACCENT } else { CONTROL }))
        .on_press(move |s: &mut S| change(s, !on));
    if on {
        track = track.child(el().w(w - h))
    }
    track.child(thumb)
}

pub fn checkbox<S: 'static>(on: bool, change: impl Fn(&mut S, bool) + 'static) -> El {
    let b = el()
        .role("checkbox")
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
    let change = Rc::new(change);
    let mut group = row().gap(2.);
    for (i, label) in labels.iter().enumerate() {
        let f = change.clone();
        group = group.child(button(
            label,
            if i == selected {
                Button::Primary
            } else {
                Button::Secondary
            },
            move |s| f(s, i),
        ));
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

pub fn slider<S: 'static>(width: f32, fraction: f32, change: impl Fn(&mut S, f32) + 'static) -> El {
    let length = (width - 14.).max(0.);
    let filled = length * fraction.clamp(0., 1.);
    row()
        .role("slider")
        .size(width, 22.)
        .center_y()
        .child(el().size(filled, 5.).fill(C::srgb(ACCENT)))
        .child(el().size(14., 14.).radius(7.).fill(C::srgb(ACCENT)))
        .child(el().size(length - filled, 5.).fill(C::srgb(CONTROL)))
        .drag_threshold(0.)
        .on_drag(move |s: &mut S, d, _| change(s, ((d.x - 7.) / (d.w - 14.).max(1.)).clamp(0., 1.)))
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
            list = list.child(button(label, Button::Ghost, move |s: &mut S| {
                let d = access(s);
                d.open = false;
                d.selected = i;
                f(s, i)
            }))
        }
    }
    list
}

pub fn text_input<S: 'static>(edit: &TextEdit, access: fn(&mut S) -> &mut TextEdit) -> El {
    rune::text_input(edit, style(FS_MD))
        .on_edit(access)
        .color(C::srgb(TEXT))
        .fill(C::srgb(CONTROL))
        .px(8.)
        .h(30.)
        .radius(RADIUS)
}

pub fn masked_input<S: 'static>(edit: &SecretInput, access: fn(&mut S) -> &mut SecretInput) -> El {
    row()
        .gap(4.)
        .child(
            rune::secret_input(edit, style(FS_MD))
                .on_secret_edit(access)
                .color(C::srgb(TEXT))
                .fill(C::srgb(CONTROL))
                .px(8.)
                .h(30.)
                .radius(RADIUS),
        )
        .child(button(
            if edit.is_revealed() { "Hide" } else { "Show" },
            Button::Ghost,
            move |s: &mut S| {
                access(s).toggle_visibility();
            },
        ))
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
