//! The clip open over the gallery: at most one, either playing or being trimmed.
use crate::{
    player_view::{wash, PlayerView, VIDEO_SLOT},
    shell::ShellView,
    theme::*,
    trimmer_view::TrimmerView,
};
use clip::app::clips::ClipEntry;
use rune::{col, row, Color as C, El, Key};

#[derive(Default)]
pub enum Media {
    #[default]
    Closed,
    Viewing(PlayerView),
    Trimming(TrimmerView),
}

impl Media {
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::Closed)
    }
    /// A trim is being exported: the trimmer must stay open until it ends.
    pub fn busy(&self) -> bool {
        matches!(self, Self::Trimming(t) if t.busy())
    }
    pub fn viewer(&self) -> Option<&PlayerView> {
        match self {
            Self::Viewing(v) => Some(v),
            _ => None,
        }
    }
    pub fn viewer_mut(&mut self) -> Option<&mut PlayerView> {
        match self {
            Self::Viewing(v) => Some(v),
            _ => None,
        }
    }
    pub fn trimmer_mut(&mut self) -> Option<&mut TrimmerView> {
        match self {
            Self::Trimming(t) => Some(t),
            _ => None,
        }
    }
    /// The open player, whether on its own or inside the trimmer.
    pub fn player_mut(&mut self) -> Option<&mut PlayerView> {
        match self {
            Self::Closed => None,
            Self::Viewing(v) => Some(v),
            Self::Trimming(t) => Some(&mut t.player),
        }
    }
}

/// Border inset on each side of a [`media_card`].
const CARD_BORDER: f32 = 1.;

/// Buttons in a [`media_card`]; the space around them is the same on every side.
pub(crate) const BUTTON_H: f32 = 28.;
const BAR_INSET: f32 = 10.;
const BAR_H: f32 = BUTTON_H + 2. * BAR_INSET;
/// Timeline row between the video and the footer.
pub(crate) const TIMELINE_H: f32 = 32.;

/// Header or footer row of a [`media_card`].
pub(crate) fn bar() -> El {
    row().w_full().h(BAR_H).px(BAR_INSET).gap(GAP).center_y()
}

/// Height of a [`media_card`] besides its video: header, timeline, footer and border.
const CHROME_H: f32 = 2. * BAR_H + TIMELINE_H + 2. * CARD_BORDER;
/// Window height that fits a whole [`media_card`].
pub(crate) const MEDIA_WINDOW_H: f32 = TITLEBAR_HEIGHT + VIDEO_SLOT.1 + CHROME_H + 14.;

fn card_width(w: f32) -> f32 {
    (VIDEO_SLOT.0 + 2. * CARD_BORDER).min(w)
}
/// Width of the video and timeline of a [`media_card`] inside an area of width `w`.
pub(crate) fn content_width(w: f32) -> f32 {
    (card_width(w) - 2. * CARD_BORDER).max(1.)
}
/// Width between the buttons at both ends of a [`bar`].
pub(crate) fn bar_width(w: f32) -> f32 {
    (content_width(w) - 2. * BAR_INSET).max(1.)
}

/// Card shared by the viewer and the trimmer, centered over the gallery.
pub(crate) fn media_card(
    key: &'static str,
    (w, h): (f32, f32),
    header: El,
    video: El,
    timeline: El,
    footer: El,
) -> El {
    let video_h = VIDEO_SLOT.1.min((h - CHROME_H).max(1.));
    let card = col()
        .key(key)
        .size(card_width(w), video_h + CHROME_H)
        .padding(CARD_BORDER)
        .radius(RADIUS)
        .fill(C::srgb(SURFACE))
        .border(1., wash(OVERLAY_BORDER))
        .on_press(|_: &mut ShellView| {})
        .child(header)
        .child(video.h(video_h))
        .child(timeline.h(TIMELINE_H))
        .child(footer);
    col()
        .key("media-overlay")
        .size(w, h)
        .center()
        .fill(rgba(OVERLAY))
        .on_press(ShellView::close_media)
        .child(card)
}

impl ShellView {
    pub fn close_media(&mut self) {
        if !self.media.is_open() || self.media.busy() {
            return;
        }
        self.media = Media::Closed;
        if let Some(builder) = &self.scrub_builder {
            builder.set_modal_active(false, None);
        }
        self.clips.restore_scroll = true;
    }
    pub fn open_player(&mut self, c: ClipEntry) {
        if self.media.busy() || self.media.viewer().is_some_and(|p| p.clip.path == c.path) {
            return;
        }
        self.media = Media::Viewing(PlayerView::new(self, c, false))
    }
    pub fn open_trim(&mut self, c: ClipEntry) {
        if self.media.busy() {
            return;
        }
        // Reuse the clip viewer's live worker (same SourceReader, cache and decode thread) when
        // trimming the clip that is already open; only open a fresh editor worker otherwise.
        let player = match std::mem::take(&mut self.media) {
            Media::Viewing(mut v) if v.clip.path == c.path && v.error.is_none() => {
                v.enter_editor();
                v
            }
            _ => PlayerView::new(self, c, true),
        };
        self.media = Media::Trimming(TrimmerView::new(self, player))
    }
    pub fn media_key(&mut self, k: &Key) -> bool {
        if self.media.busy() {
            return true;
        }
        match k {
            Key::Escape => self.close_media(),
            Key::Text(x) if x == " " => self.toggle_play(),
            Key::Text(x) if x.eq_ignore_ascii_case("m") => self.change_audio(None, true),
            _ => {
                return match &mut self.media {
                    Media::Closed => false,
                    Media::Viewing(v) => v.key(k),
                    Media::Trimming(t) => t.key(k),
                }
            }
        }
        true
    }
}
