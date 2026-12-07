//! Reusable GPUI primitives: buttons, switches, checkboxes, segmented controls, sliders,
//! dropdowns, meters, text input, shared page/card layout helpers and image rendering.
//!
//! Widgets in this module are stateless render functions. Anything that must survive between
//! frames (dropdown open state, input text) lives either in the caller's view or in a small
//! [`DropdownState`] handle it owns.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    canvas, div, px, relative, rgb, rgba, Animation, AnimationExt, AnyElement, App, Bounds,
    ClipboardItem, Context, Corners, Div, ElementId, FocusHandle, Font, FontFeatures, FontStyle,
    FontWeight, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, RenderImage, Rgba, SharedString, Size, Stateful, Window,
};

pub use clip::ui_kit::theme::fmt_secs;

use crate::theme::{
    self, ACCENT, BG, BORDER, CONTROL, CONTROL_HOVER, DANGER, DANGER_HOVER, FS_CAP, FS_MD, FS_SM,
    MUTED, RADIUS, SELECTION, SURFACE, TEXT,
};

// ---- shared layout metrics ----------------------------------------------------------------

/// The 16px gutter every page uses inside the 880px window.
pub const PAGE_PADDING: f32 = 16.0;
/// Gap between stacked cards and columns on Settings and Cloud pages.
pub const CARD_GAP: f32 = 6.0;
/// Minimum height of a single-row settings/cloud surface card.
pub const CARD_MIN_HEIGHT: f32 = 46.0;

// ---- formatting & typography --------------------------------------------------------------

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1e3;
    const MB: f64 = 1e6;
    const GB: f64 = 1e9;
    let n = bytes as f64;
    if n >= GB {
        format!("{:.2} GB", n / GB)
    } else if n >= MB {
        format!("{} MB", (n / MB).round().max(1.0) as u64)
    } else if n >= KB {
        format!("{} KB", (n / KB).round().max(1.0) as u64)
    } else {
        format!("{bytes} B")
    }
}

pub fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Cached OpenType `tnum` font so live numeric readouts stay aligned without per-frame allocations.
pub fn tabular_font() -> Font {
    static FONT: OnceLock<Font> = OnceLock::new();
    FONT.get_or_init(|| Font {
        family: theme::font_family().into(),
        features: FontFeatures(Arc::new(vec![("tnum".to_string(), 1)])),
        fallbacks: None,
        weight: FontWeight::default(),
        style: FontStyle::default(),
    })
    .clone()
}

/// Channel-wise blend of two opaque hex colours.
fn mix(from: u32, to: u32, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let lerp = |shift: u32| {
        let a = ((from >> shift) & 0xFF) as f32;
        let b = ((to >> shift) & 0xFF) as f32;
        (a + (b - a) * t).round() / 255.0
    };
    Rgba {
        r: lerp(16),
        g: lerp(8),
        b: lerp(0),
        a: 1.0,
    }
}

// ---- shared card & page chrome ------------------------------------------------------------

pub fn card() -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.0))
        .min_h(px(CARD_MIN_HEIGHT))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(RADIUS))
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgba(BORDER))
}

pub fn card_stack() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .min_h(px(CARD_MIN_HEIGHT))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(RADIUS))
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgba(BORDER))
}

pub fn card_label(text: &'static str, width: f32) -> Div {
    div()
        .w(px(width))
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_size(px(FS_SM))
        .text_color(rgb(MUTED))
        .child(text)
}

pub fn flex_row_end() -> Div {
    div()
        .flex()
        .flex_1()
        .min_w(px(0.0))
        .items_center()
        .justify_end()
        .gap_2()
}

pub fn inner_row() -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .w_full()
        .gap_2()
}

/// Label on the left, control flush right.
pub fn card_row(label: impl IntoElement, control: impl IntoElement) -> AnyElement {
    card()
        .child(label)
        .child(flex_row_end().child(control))
        .into_any_element()
}

/// Scrollable page wrapper with a measured natural-height inner column (for window height fitting).
pub fn measured_page(
    id: &'static str,
    error: Option<SharedString>,
    measured: Rc<Cell<f32>>,
    body: impl IntoElement,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .p(px(PAGE_PADDING))
        .overflow_y_scroll()
        .child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(px(CARD_GAP))
                .children(error.map(|err| {
                    div()
                        .flex_shrink_0()
                        .text_size(px(FS_SM))
                        .text_color(rgb(DANGER))
                        .child(err)
                }))
                .child(body)
                .child(measure_height(measured)),
        )
}

// ---- images -------------------------------------------------------------------------------

/// Wraps an already-BGRA pixel buffer as a GPUI `RenderImage` (Windows DXGI expects BGRA).
pub fn bgra_to_render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buffer: image::ImageBuffer<image::Rgba<u8>, Vec<u8>> =
        image::ImageBuffer::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}

/// Paints `image` inside its parent bounds keeping aspect ratio: `cover` crops (`object-fit: cover`),
/// `!cover` letterboxes (`object-fit: contain`).
pub fn fitted_image(image: Arc<RenderImage>, corners: Corners<Pixels>, cover: bool) -> AnyElement {
    let size = image.size(0);
    let aspect = if size.height.0 > 0 {
        size.width.0 as f32 / size.height.0 as f32
    } else {
        16.0 / 9.0
    };
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let wider = width / height.max(1.0) > aspect;
            let (fit_w, fit_h) = if wider == cover {
                (width, width / aspect.max(0.01))
            } else {
                (height * aspect, height)
            };
            let target = Bounds {
                origin: Point {
                    x: bounds.origin.x + px((width - fit_w) / 2.0),
                    y: bounds.origin.y + px((height - fit_h) / 2.0),
                },
                size: Size {
                    width: px(fit_w),
                    height: px(fit_h),
                },
            };
            window
                .paint_image(target, corners, image.clone(), 0, false)
                .ok();
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

// ---- buttons ------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerSolid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonSize {
    /// 30px: page-level actions.
    Regular,
    /// 22px: clips toolbar.
    Toolbar,
    /// 32px: modal footers.
    Modal,
    /// 24px: inline pills (titlebar update pill, badges).
    Xs,
}

impl ButtonSize {
    fn metrics(self) -> (f32, f32, f32) {
        match self {
            ButtonSize::Regular => (30.0, 12.0, FS_MD),
            ButtonSize::Toolbar => (22.0, 9.0, FS_SM),
            ButtonSize::Modal => (32.0, 14.0, FS_MD),
            ButtonSize::Xs => (24.0, 10.0, FS_SM),
        }
    }
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (h, pad_x, font) = size.metrics();
    let mut el = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .h(px(h))
        .px(px(pad_x))
        .rounded(px(RADIUS))
        .text_size(px(font))
        .font_weight(FontWeight::MEDIUM)
        .child(label.into());

    el = match variant {
        ButtonVariant::Primary => el.bg(rgb(ACCENT)).text_color(rgb(BG)),
        ButtonVariant::Secondary => el
            .bg(rgb(CONTROL))
            .border_1()
            .border_color(rgba(BORDER))
            .text_color(rgb(TEXT)),
        ButtonVariant::Ghost => el.text_color(rgb(MUTED)),
        ButtonVariant::Danger => el.text_color(rgb(DANGER)),
        ButtonVariant::DangerSolid => el.bg(rgb(DANGER)).text_color(rgb(0xFFFFFF)),
    };

    if disabled {
        return el.opacity(0.45).cursor_not_allowed().into_any_element();
    }

    el = match variant {
        ButtonVariant::Primary => el.hover(|s| s.bg(rgb(0xF6F6F8))),
        ButtonVariant::Secondary | ButtonVariant::Ghost => el.hover(|s| s.bg(rgb(CONTROL_HOVER))),
        ButtonVariant::Danger => el.hover(|s| s.bg(rgba(DANGER_HOVER))),
        ButtonVariant::DangerSolid => el.hover(|s| s.bg(rgb(0xF25A5A))),
    };

    el.cursor_pointer().on_click(on_click).into_any_element()
}

// ---- switches & checkboxes ----------------------------------------------------------------

thread_local! {
    /// Value every switch rendered the last time its id was painted.
    ///
    /// A switch animates only when the value differs from the one it last rendered; a mount or
    /// tab switch paints the settled state instead of sliding every toggle into place.
    static LAST_VALUE: RefCell<HashMap<&'static str, bool>> = RefCell::new(HashMap::new());
}

fn switch_track(width: f32, height: f32, thumb: f32, inset: f32, x: f32, blend: f32) -> Div {
    div()
        .relative()
        .flex_shrink_0()
        .w(px(width))
        .h(px(height))
        .rounded_full()
        .bg(mix(CONTROL, ACCENT, blend))
        .child(
            div()
                .absolute()
                .top(px(inset))
                .left(px(x))
                .size(px(thumb))
                .rounded_full()
                .bg(mix(MUTED, BG, blend)),
        )
}

/// Animated switch: 40x22 (regular) or 34x18 (small, clips toolbar).
pub fn toggle_switch(
    id: &'static str,
    checked: bool,
    small: bool,
    disabled: bool,
    on_toggle: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (width, height, thumb) = if small {
        (34.0, 18.0, 14.0)
    } else {
        (40.0, 22.0, 18.0)
    };
    let inset = 2.0;
    let off = inset;
    let on = width - thumb - inset;

    let animate = LAST_VALUE.with(|last| {
        let mut last = last.borrow_mut();
        let changed = last.get(id).is_some_and(|value| *value != checked);
        last.insert(id, checked);
        changed && !clip::ui_kit::theme::reduced_motion()
    });

    let track: AnyElement = if animate {
        let (from, to) = if checked { (off, on) } else { (on, off) };
        let suffix = if checked { "on" } else { "off" };
        let anim_id = ElementId::Name(SharedString::from(format!("{id}:{suffix}")));
        div()
            .with_animation(
                anim_id,
                Animation::new(Duration::from_millis(120)),
                move |el, delta| {
                    let x = from + (to - from) * delta;
                    let blend = if checked { delta } else { 1.0 - delta };
                    el.child(switch_track(width, height, thumb, inset, x, blend))
                },
            )
            .into_any_element()
    } else {
        let (x, blend) = if checked { (on, 1.0) } else { (off, 0.0) };
        switch_track(width, height, thumb, inset, x, blend).into_any_element()
    };

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .w(px(width))
        .h(px(height))
        .when(disabled, |el| el.opacity(0.45).cursor_not_allowed())
        .when(!disabled, |el| {
            el.cursor_pointer().on_click(move |_, window, cx| {
                on_toggle(!checked, window, cx);
                window.refresh();
            })
        })
        .child(track)
        .into_any_element()
}

/// 16x16 checkbox with a checkmark plus a clickable label.
pub fn checkbox(
    id: &'static str,
    checked: bool,
    label: impl Into<SharedString>,
    disabled: bool,
    on_toggle: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let boxed = div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(16.0))
        .rounded(px(3.0))
        .border_1()
        .border_color(rgba(BORDER))
        .when(checked, |el| {
            el.bg(rgb(ACCENT))
                .text_color(rgb(BG))
                .text_size(px(FS_CAP))
                .font_weight(FontWeight::BOLD)
                .child("✓")
        });

    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .flex_shrink_0()
        .when(disabled, |el| el.opacity(0.45))
        .when(!disabled, |el| {
            el.cursor_pointer().on_click(move |_, window, cx| {
                on_toggle(!checked, window, cx);
                window.refresh();
            })
        })
        .child(boxed)
        .child(
            div()
                .text_size(px(FS_SM))
                .text_color(rgb(TEXT))
                .child(label.into()),
        )
        .into_any_element()
}

// ---- segmented control --------------------------------------------------------------------

/// 28px segmented control; the active segment keeps its look under the cursor.
pub fn segmented_control(
    id: &'static str,
    options: &[(&'static str, &'static str)],
    active: usize,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_select = Rc::new(on_select);
    div()
        .id(id)
        .flex()
        .items_center()
        .flex_shrink_0()
        .h(px(28.0))
        .p(px(2.0))
        .gap(px(2.0))
        .rounded(px(RADIUS))
        .bg(rgb(CONTROL))
        .children(options.iter().enumerate().map(|(ix, &(key, label))| {
            let selected = ix == active;
            let on_select = on_select.clone();
            div()
                .id(ElementId::Name(SharedString::from(format!("{id}:{key}"))))
                .flex()
                .items_center()
                .h_full()
                .px_3()
                .rounded(px(RADIUS))
                .text_size(px(FS_SM))
                .font_weight(FontWeight::MEDIUM)
                .when(selected, |el| {
                    el.bg(rgb(CONTROL_HOVER)).text_color(rgb(TEXT))
                })
                .when(!selected, |el| {
                    el.text_color(rgb(MUTED))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(CONTROL_HOVER)).text_color(rgb(TEXT)))
                        .on_click(move |_, window, cx| on_select(ix, window, cx))
                })
                .child(label)
        }))
        .into_any_element()
}

// ---- slider -------------------------------------------------------------------------------

/// Horizontal slider: 5px rail, 14px thumb, live preview while dragging.
///
/// `on_change(value, committed, ..)` fires on every mouse move during a drag and once with
/// `committed = true` on release, so a caller can preview cheaply and persist once.
pub fn slider(
    id: &'static str,
    value: f32,
    min: f32,
    max: f32,
    disabled: bool,
    on_change: impl Fn(f32, bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    const HIT_HEIGHT: f32 = 22.0;
    const TRACK_HEIGHT: f32 = 5.0;
    const THUMB: f32 = 14.0;
    const INSET: f32 = THUMB / 2.0;

    let span = (max - min).abs().max(f32::EPSILON);
    let fraction = ((value - min) / span).clamp(0.0, 1.0);
    let captured: Rc<RefCell<Option<Bounds<Pixels>>>> = Rc::new(RefCell::new(None));
    let on_change = Rc::new(on_change);

    let emit = {
        let captured = captured.clone();
        let on_change = on_change.clone();
        move |position: Point<Pixels>, committed: bool, window: &mut Window, cx: &mut App| {
            let Some(bounds) = *captured.borrow() else {
                return;
            };
            let width = (f32::from(bounds.size.width) - 2.0 * INSET).max(1.0);
            let rel = ((f32::from(position.x) - f32::from(bounds.origin.x) - INSET) / width)
                .clamp(0.0, 1.0);
            on_change(min + rel * span, committed, window, cx);
        }
    };

    let capture = captured.clone();
    let el = div()
        .id(id)
        .relative()
        .flex()
        .items_center()
        .flex_shrink_0()
        .w_full()
        .h(px(HIT_HEIGHT))
        .when(disabled, |el| el.opacity(0.45).cursor_not_allowed())
        .when(!disabled, |el| {
            let (down, moved, up) = (emit.clone(), emit.clone(), emit.clone());
            el.cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
                    down(ev.position, false, window, cx);
                })
                .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        moved(ev.position, false, window, cx);
                    }
                })
                .on_mouse_up(MouseButton::Left, move |ev: &MouseUpEvent, window, cx| {
                    up(ev.position, true, window, cx);
                })
        })
        .child(
            canvas(
                move |bounds, _, _| *capture.borrow_mut() = Some(bounds),
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        );

    let top = (HIT_HEIGHT - TRACK_HEIGHT) / 2.0;
    el.child(
        div()
            .absolute()
            .left(px(INSET))
            .right(px(INSET))
            .top_0()
            .bottom_0()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(top))
                    .w_full()
                    .h(px(TRACK_HEIGHT))
                    .rounded_full()
                    .bg(rgb(CONTROL)),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(top))
                    .w(relative(fraction))
                    .h(px(TRACK_HEIGHT))
                    .rounded_full()
                    .bg(rgb(ACCENT)),
            )
            .child(
                div()
                    .absolute()
                    .top(px((HIT_HEIGHT - THUMB) / 2.0))
                    .left(relative(fraction))
                    .ml(px(-THUMB / 2.0))
                    .size(px(THUMB))
                    .rounded_full()
                    .bg(rgb(ACCENT)),
            ),
    )
    .into_any_element()
}

// ---- dropdown -----------------------------------------------------------------------------

/// Holds the open flag of a [`select_dropdown`]; the owning view keeps it in a field.
#[derive(Clone, Default)]
pub struct DropdownState {
    open: Rc<Cell<bool>>,
}

impl DropdownState {
    pub fn is_open(&self) -> bool {
        self.open.get()
    }

    pub fn close(&self) {
        self.open.set(false);
    }
}

pub fn select_dropdown(
    id: &'static str,
    state: &DropdownState,
    options: Vec<SharedString>,
    selected: usize,
    disabled: bool,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_select = Rc::new(on_select);
    let open = state.is_open();
    let toggle = state.open.clone();
    let label = options.get(selected).cloned().unwrap_or_else(|| "—".into());

    let trigger = div()
        .id(ElementId::Name(SharedString::from(format!("{id}:trigger"))))
        .flex()
        .items_center()
        .justify_between()
        .h(px(28.0))
        .px_2()
        .w_full()
        .rounded(px(RADIUS))
        .bg(rgb(CONTROL))
        .border_1()
        .border_color(rgba(BORDER))
        .text_size(px(FS_SM))
        .text_color(rgb(TEXT))
        .when(disabled, |el| el.opacity(0.45).cursor_not_allowed())
        .when(!disabled, |el| {
            el.cursor_pointer().on_click(move |_, window, _| {
                toggle.set(!toggle.get());
                window.refresh();
            })
        })
        .child(label)
        .child(
            div()
                .text_size(px(FS_CAP))
                .text_color(rgb(MUTED))
                .child(if open { "▴" } else { "▾" }),
        );

    let popup = open.then(|| {
        div()
            .absolute()
            .top(px(30.0))
            .left_0()
            .w_full()
            .flex()
            .flex_col()
            .py_1()
            .rounded(px(RADIUS))
            .bg(rgb(0x101114))
            .border_1()
            .border_color(rgba(BORDER))
            .children(options.into_iter().enumerate().map(|(ix, option)| {
                let on_select = on_select.clone();
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "{id}:option:{ix}"
                    ))))
                    .flex()
                    .items_center()
                    .h(px(28.0))
                    .px_2()
                    .text_size(px(FS_SM))
                    .text_color(rgb(if ix == selected { TEXT } else { MUTED }))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(CONTROL_HOVER)).text_color(rgb(TEXT)))
                    .child(option)
                    .on_click(move |_, window, cx| {
                        on_select(ix, window, cx);
                        window.refresh();
                    })
            }))
    });

    div()
        .id(id)
        .relative()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .w_full()
        .child(trigger)
        .children(popup)
        .into_any_element()
}

// ---- meter --------------------------------------------------------------------------------

/// 4px usage bar; turns red at 90% and above.
pub fn meter(id: &'static str, fraction: f32) -> AnyElement {
    let fraction = fraction.clamp(0.0, 1.0);
    let fill = if fraction >= 0.9 { DANGER } else { ACCENT };
    div()
        .id(id)
        .w_full()
        .h(px(4.0))
        .rounded_full()
        .bg(rgb(CONTROL))
        .child(
            div()
                .w(relative(fraction))
                .h_full()
                .rounded_full()
                .bg(rgb(fill)),
        )
        .into_any_element()
}

// ---- text input ---------------------------------------------------------------------------

/// A focusable single-line text input with caret, selection and clipboard support.
pub struct TextField {
    id: &'static str,
    focus: FocusHandle,
    chars: Vec<char>,
    caret: usize,
    /// Selection anchor: `None` while the caret moves alone.
    anchor: Option<usize>,
    placeholder: SharedString,
    masked: bool,
    revealed: bool,
    max_len: usize,
}

impl TextField {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            id: "text-field",
            focus: cx.focus_handle(),
            chars: Vec::new(),
            caret: 0,
            anchor: None,
            placeholder: placeholder.into(),
            masked: false,
            revealed: false,
            max_len: 260,
        }
    }

    /// Distinct element ids keep several fields on one page from sharing hover state.
    pub fn with_id(mut self, id: &'static str) -> Self {
        self.id = id;
        self
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub fn value(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn set_value(&mut self, value: &str) {
        self.chars = value.chars().take(self.max_len).collect();
        self.caret = self.chars.len();
        self.anchor = None;
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>) {
        self.placeholder = placeholder.into();
    }

    pub fn set_max_len(&mut self, max_len: usize) {
        self.max_len = max_len;
        if self.chars.len() > max_len {
            self.chars.truncate(max_len);
            self.caret = self.caret.min(max_len);
        }
    }

    /// Masks the value behind dots and shows a "Show"/"Hide" toggle.
    pub fn set_masked(&mut self, masked: bool) {
        self.masked = masked;
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.chars.len();
    }

    fn selection(&self) -> Option<(usize, usize)> {
        self.anchor
            .filter(|&a| a != self.caret)
            .map(|a| (a.min(self.caret), a.max(self.caret)))
    }

    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            return false;
        };
        self.chars.drain(start..end);
        self.caret = start;
        self.anchor = None;
        true
    }

    fn insert(&mut self, text: &str) {
        self.delete_selection();
        let room = self.max_len.saturating_sub(self.chars.len());
        for ch in text.chars().filter(|c| !c.is_control()).take(room) {
            self.chars.insert(self.caret, ch);
            self.caret += 1;
        }
        self.anchor = None;
    }

    fn move_caret(&mut self, to: usize, extend: bool) {
        if extend {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = to.min(self.chars.len());
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let key = keystroke.key.as_str();
        let shift = keystroke.modifiers.shift;

        if keystroke.modifiers.control || keystroke.modifiers.platform {
            match key {
                "a" => {
                    self.select_all();
                    cx.stop_propagation();
                    cx.notify();
                }
                "c" | "x" => {
                    if let Some((start, end)) = self.selection() {
                        let text: String = self.chars[start..end].iter().collect();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        if key == "x" {
                            self.delete_selection();
                            cx.notify();
                        }
                    }
                    cx.stop_propagation();
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.insert(&text);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        match key {
            "backspace" => {
                if !self.delete_selection() && self.caret > 0 {
                    self.caret -= 1;
                    self.chars.remove(self.caret);
                }
                cx.stop_propagation();
            }
            "delete" => {
                if !self.delete_selection() && self.caret < self.chars.len() {
                    self.chars.remove(self.caret);
                }
                cx.stop_propagation();
            }
            "left" => {
                let to = match self.selection() {
                    Some((start, _)) if !shift => start,
                    _ => self.caret.saturating_sub(1),
                };
                self.move_caret(to, shift);
                cx.stop_propagation();
            }
            "right" => {
                let to = match self.selection() {
                    Some((_, end)) if !shift => end,
                    _ => self.caret + 1,
                };
                self.move_caret(to, shift);
                cx.stop_propagation();
            }
            "home" | "up" => {
                self.move_caret(0, shift);
                cx.stop_propagation();
            }
            "end" | "down" => {
                self.move_caret(self.chars.len(), shift);
                cx.stop_propagation();
            }
            "escape" => {
                window.blur();
                cx.notify();
                return;
            }
            "enter" | "tab" => return,
            _ => {
                if let Some(text) = &keystroke.key_char {
                    self.insert(text);
                }
            }
        }
        cx.notify();
    }

    fn slice_text(&self, range: std::ops::Range<usize>) -> String {
        if self.masked && !self.revealed {
            std::iter::repeat_n('•', range.len()).collect()
        } else {
            self.chars[range].iter().collect()
        }
    }

    fn run(text: String) -> Div {
        div()
            .flex_shrink_0()
            .text_size(px(FS_MD))
            .text_color(rgb(TEXT))
            .child(text)
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let len = self.chars.len();
        let selection = self.selection();
        let (sel_start, sel_end) = selection.unwrap_or((self.caret, self.caret));
        let (sel_start, sel_end) = (sel_start.min(len), sel_end.min(len));

        let mut row = div()
            .id(ElementId::Name(SharedString::from(format!("{}:input", self.id))))
            .flex()
            .items_center()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .overflow_hidden()
            .text_size(px(FS_MD));

        if len == 0 {
            if focused {
                row = row.child(div().w(px(1.5)).h(px(14.0)).flex_shrink_0().bg(rgb(ACCENT)));
            }
            row = row.child(
                div()
                    .text_size(px(FS_MD))
                    .text_color(rgb(MUTED))
                    .child(self.placeholder.clone()),
            );
        } else {
            if sel_start > 0 {
                row = row.child(Self::run(self.slice_text(0..sel_start)));
            }
            if selection.is_some() {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .rounded(px(2.0))
                        .bg(rgba(SELECTION))
                        .text_size(px(FS_MD))
                        .text_color(rgb(TEXT))
                        .child(self.slice_text(sel_start..sel_end)),
                );
            } else if focused {
                row = row.child(div().w(px(1.5)).h(px(14.0)).flex_shrink_0().bg(rgb(ACCENT)));
            }
            if sel_end < len {
                row = row.child(Self::run(self.slice_text(sel_end..len)));
            }
        }

        let reveal = self.masked.then(|| {
            let revealed = self.revealed;
            div()
                .id(ElementId::Name(SharedString::from(format!("{}:reveal", self.id))))
                .flex()
                .flex_shrink_0()
                .px_2()
                .text_size(px(FS_CAP))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(MUTED))
                .cursor_pointer()
                .hover(|style| style.text_color(rgb(TEXT)))
                .child(if revealed { "Hide" } else { "Show" })
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                    this.revealed = !revealed;
                    window.refresh();
                    cx.notify();
                }))
        });

        div()
            .id(self.id)
            .flex()
            .items_center()
            .gap_1()
            .min_w(px(0.0))
            .w_full()
            .h(px(28.0))
            .px_2()
            .rounded(px(RADIUS))
            .bg(rgb(CONTROL))
            .border_1()
            .border_color(if focused { rgba(0xE4E4E7AA) } else { rgba(BORDER) })
            .cursor_text()
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    let was_focused = this.focus.is_focused(window);
                    window.focus(&this.focus);
                    if !was_focused {
                        this.select_all();
                    }
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key(event, window, cx);
            }))
            .child(row)
            .children(reveal)
    }
}

/// Muted one-line helper/caption under or beside a control.
pub fn hint_text(text: impl Into<SharedString>) -> Div {
    div()
        .flex_shrink_0()
        .text_size(px(FS_CAP))
        .text_color(rgb(MUTED))
        .child(text.into())
}

/// Dense red error line; renders nothing when empty.
pub fn error_text(text: Option<SharedString>) -> AnyElement {
    let Some(text) = text else {
        return div().into_any_element();
    };
    div()
        .flex_shrink_0()
        .text_size(px(FS_SM))
        .text_color(rgb(DANGER))
        .child(text)
        .into_any_element()
}

/// Transparent child that writes its own height into `height` every frame.
pub fn measure_height(height: Rc<Cell<f32>>) -> AnyElement {
    canvas(
        move |bounds, _, _| height.set(f32::from(bounds.size.height)),
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

/// Runs `work` on the background executor and delivers its output back to `this` on the UI thread.
pub fn spawn_bg<V: 'static, T: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let out = cx.background_executor().spawn(async move { work() }).await;
        this.update(cx, |this, cx| done(this, out, cx)).ok();
    })
    .detach();
}
