//! Google Material Icons-style vector icons, painted with `canvas` + `PathBuilder`.
//!
//! Geometry is authored on a 16-unit grid and scaled to whatever box the caller asks for, so one
//! set of paths stays crisp at the gallery's 14px toolbar buttons and the player's 18px controls.

use gpui::prelude::*;
use gpui::{
    canvas, div, px, rgb, rgba, AnyElement, App, ClickEvent, ElementId, FontWeight, IntoElement,
    PathBuilder, Pixels, Point, Render, Rgba, SharedString, Window,
};

use crate::theme::{
    BORDER, CONTROL, CONTROL_HOVER, DANGER, DANGER_HOVER, FS_CAP, MUTED, RADIUS, TEXT,
};

/// Edge of the player overlay's square icon buttons.
const ICON_BUTTON: f32 = 30.0;
/// Icon box inside [`ICON_BUTTON`]: 6px of breathing room on every side.
const ICON_GLYPH: f32 = 18.0;
/// Grid the paths below are drawn on.
const ICON_UNITS: f32 = 16.0;
const ICON_STROKE: f32 = 1.4;
const CONTROL_HOVER_BORDER: u32 = 0xFFFFFF2E;
const DANGER_HOVER_BORDER: u32 = 0xEF444447;

// ---- geometry -----------------------------------------------------------------------------

/// The icon set the shell paints. Shapes follow Material Icons, redrawn as single-weight strokes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// `content_cut`: scissors.
    Cut,
    /// `folder_open`.
    FolderOpen,
    /// `edit`: pencil.
    Edit,
    /// `delete`: trash can.
    Delete,
    /// `arrow_back`: arrow pointing left.
    ArrowBack,
    /// `volume_up`: speaker plus two waves.
    VolumeUp,
    /// `volume_down`: speaker plus one wave.
    VolumeDown,
    /// `volume_off`: speaker plus X.
    VolumeOff,
    /// `play_arrow`: triangle pointing right.
    Play,
    /// `pause`: two vertical bars.
    Pause,
}

impl Icon {
    fn draw(self, p: &mut IconPath) {
        match self {
            Self::Cut => {
                p.circle(3.6, 12.4, 1.6);
                p.circle(12.4, 12.4, 1.6);
                p.mv(4.7, 11.3);
                p.ln(12.8, 2.0);
                p.mv(11.3, 11.3);
                p.ln(3.2, 2.0);
            }
            Self::FolderOpen => {
                p.mv(1.9, 12.4);
                p.ln(1.9, 4.6);
                p.quad(2.8, 3.7, 1.9, 3.7);
                p.ln(5.8, 3.7);
                p.ln(7.2, 5.4);
                p.ln(11.6, 5.4);
                p.ln(11.6, 8.0);
                p.mv(1.9, 12.4);
                p.ln(4.4, 8.0);
                p.ln(14.1, 8.0);
                p.ln(11.6, 12.4);
                p.close();
            }
            Self::Edit => {
                p.mv(11.1, 2.6);
                p.ln(13.4, 4.9);
                p.ln(5.4, 12.9);
                p.ln(3.1, 12.9);
                p.ln(3.1, 10.6);
                p.close();
                p.mv(9.4, 4.3);
                p.ln(11.7, 6.6);
            }
            Self::Delete => {
                p.mv(2.6, 4.4);
                p.ln(13.4, 4.4);
                p.mv(6.2, 4.4);
                p.ln(6.2, 3.1);
                p.quad(6.9, 2.4, 6.2, 2.4);
                p.ln(9.1, 2.4);
                p.quad(9.8, 3.1, 9.8, 2.4);
                p.ln(9.8, 4.4);
                p.mv(4.1, 4.4);
                p.ln(4.7, 12.6);
                p.quad(5.6, 13.4, 4.7, 13.4);
                p.ln(10.4, 13.4);
                p.quad(11.3, 12.6, 11.3, 13.4);
                p.ln(11.9, 4.4);
                p.mv(6.7, 6.7);
                p.ln(6.7, 10.9);
                p.mv(9.3, 6.7);
                p.ln(9.3, 10.9);
            }
            Self::ArrowBack => {
                p.mv(12.8, 8.0);
                p.ln(3.2, 8.0);
                p.mv(7.4, 3.8);
                p.ln(3.2, 8.0);
                p.ln(7.4, 12.2);
            }
            Self::VolumeUp => {
                p.speaker();
                p.arc(7.4, 8.0, 3.0, -52.0, 52.0);
                p.arc(7.4, 8.0, 5.4, -52.0, 52.0);
            }
            Self::VolumeDown => {
                p.speaker();
                p.arc(7.4, 8.0, 3.4, -52.0, 52.0);
            }
            Self::VolumeOff => {
                p.speaker();
                p.mv(9.6, 5.8);
                p.ln(14.0, 10.2);
                p.mv(14.0, 5.8);
                p.ln(9.6, 10.2);
            }
            Self::Play => {
                p.mv(5.4, 3.2);
                p.ln(12.8, 8.0);
                p.ln(5.4, 12.8);
                p.close();
            }
            Self::Pause => {
                p.mv(4.6, 3.2);
                p.ln(6.6, 3.2);
                p.ln(6.6, 12.8);
                p.ln(4.6, 12.8);
                p.close();
                p.mv(9.4, 3.2);
                p.ln(11.4, 3.2);
                p.ln(11.4, 12.8);
                p.ln(9.4, 12.8);
                p.close();
            }
        }
    }
}

/// Builds a `PathBuilder` from the 16-unit icon grid.
pub struct IconPath {
    path: PathBuilder,
    origin: Point<Pixels>,
    scale: f32,
}

impl IconPath {
    pub fn new(origin: Point<Pixels>, box_size: f32) -> Self {
        let scale = box_size / ICON_UNITS;
        Self {
            path: PathBuilder::stroke(px(ICON_STROKE * scale)),
            origin,
            scale,
        }
    }

    fn at(&self, x: f32, y: f32) -> Point<Pixels> {
        Point {
            x: self.origin.x + px(x * self.scale),
            y: self.origin.y + px(y * self.scale),
        }
    }

    pub fn mv(&mut self, x: f32, y: f32) {
        self.path.move_to(self.at(x, y));
    }

    pub fn ln(&mut self, x: f32, y: f32) {
        self.path.line_to(self.at(x, y));
    }

    /// Quadratic corner ending at `(x, y)` with its control point at `(cx, cy)`.
    pub fn quad(&mut self, x: f32, y: f32, cx: f32, cy: f32) {
        self.path.curve_to(self.at(x, y), self.at(cx, cy));
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32) {
        let radii = Point {
            x: px(r * self.scale),
            y: px(r * self.scale),
        };
        let (start, end) = (self.at(cx - r, cy), self.at(cx + r, cy));
        self.path.move_to(start);
        self.path.arc_to(radii, px(0.0), false, true, end);
        self.path.arc_to(radii, px(0.0), false, true, start);
    }

    /// Stroked arc around `(cx, cy)` between two angles in degrees, screen-clockwise.
    pub fn arc(&mut self, cx: f32, cy: f32, r: f32, from: f32, to: f32) {
        let point = |deg: f32| {
            let rad = deg.to_radians();
            (cx + r * rad.cos(), cy + r * rad.sin())
        };
        let (x0, y0) = point(from);
        let (x1, y1) = point(to);
        let radii = Point {
            x: px(r * self.scale),
            y: px(r * self.scale),
        };
        self.path.move_to(self.at(x0, y0));
        self.path.arc_to(
            radii,
            px(0.0),
            (to - from).abs() > 180.0,
            to > from,
            self.at(x1, y1),
        );
    }

    pub fn close(&mut self) {
        self.path.close();
    }

    pub fn paint(self, window: &mut Window, color: Rgba) {
        if let Ok(path) = self.path.build() {
            window.paint_path(path, color);
        }
    }

    /// The cone and body every volume icon shares.
    fn speaker(&mut self) {
        self.mv(1.9, 6.1);
        self.ln(4.6, 6.1);
        self.ln(7.4, 3.0);
        self.ln(7.4, 13.0);
        self.ln(4.6, 9.9);
        self.ln(1.9, 9.9);
        self.close();
    }
}

/// Paints `icon` into a `box_size` square at the element's origin.
pub fn icon_element(icon: Icon, color: Rgba, box_size: f32) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let mut path = IconPath::new(bounds.origin, box_size);
            icon.draw(&mut path);
            path.paint(window, color);
        },
    )
    .w(px(box_size))
    .h(px(box_size))
    .into_any_element()
}

// ---- controls -----------------------------------------------------------------------------

/// Bordered square icon button: the gallery toolbar's style, sized for the player overlay.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: Icon,
    tip: &'static str,
    danger: bool,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (hover_bg, hover_border) = if danger {
        (rgba(DANGER_HOVER), rgba(DANGER_HOVER_BORDER))
    } else {
        (rgba(CONTROL_HOVER), rgba(CONTROL_HOVER_BORDER))
    };
    let color = if danger { DANGER } else { MUTED };
    let el = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(ICON_BUTTON))
        .rounded(px(RADIUS))
        .bg(rgb(CONTROL))
        .border_1()
        .border_color(rgba(BORDER))
        .child(icon_element(icon, rgb(color), ICON_GLYPH))
        .tooltip(move |_, cx| cx.new(|_| IconTooltip::new(tip)).into());

    if disabled {
        return el.opacity(0.4).cursor_not_allowed().into_any_element();
    }

    el.hover(move |style| style.bg(hover_bg).border_color(hover_border))
        .cursor_pointer()
        .on_click(on_click)
        .into_any_element()
}

pub struct IconTooltip {
    label: SharedString,
}

impl IconTooltip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl Render for IconTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(7.0))
            .py(px(3.0))
            .rounded(px(3.0))
            .bg(rgb(CONTROL))
            .border_1()
            .border_color(rgba(BORDER))
            .text_size(px(FS_CAP))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(TEXT))
            .child(self.label.clone())
    }
}
