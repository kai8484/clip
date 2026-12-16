//! Clips gallery: the 3-column thumbnail grid, its preview pipeline and the clip context menu.
//!
//! The shell stays the owner of the clip list, the selection and the modals; this view renders
//! the grid from the snapshot the shell pushes in when state changes and reports interactions
//! back as [`ClipsEvent`]s.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    canvas, div, px, rgb, rgba, AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context,
    Corners, ElementId, EventEmitter, FocusHandle, FontWeight, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Point, Render, RenderImage, Rgba, ScrollHandle,
    SharedString, Window,
};

use clip::app::clips::{ClipEntry, ClipPreview};
use clip::app::runtime::SharedApp;
use clip::log::log;

use crate::icons::{IconPath, IconTooltip};
use crate::share::{share_spec, ShareAction, COPIED_FEEDBACK};

use crate::theme::{
    ACCENT, BORDER, CONTROL, CONTROL_HOVER, DANGER, DANGER_HOVER, FS_CAP, FS_MD, FS_SM, FS_TITLE,
    MUTED, RADIUS, SURFACE, SURFACE_DEEP, TEXT, WINDOW_WIDTH,
};
use crate::widgets::{
    bgra_to_render_image, button, fitted_image, fmt_secs, format_bytes, measure_height, spawn_bg,
    ButtonSize, ButtonVariant, PAGE_PADDING,
};

// ---- metrics ------------------------------------------------------------------------------

const GRID_GAP: f32 = 8.0;
const COLUMNS: usize = 3;
/// The gallery caps at two rows: past that the grid scrolls instead of growing the window.
const MAX_ROWS: usize = 2;
const CARD_WIDTH: f32 =
    (WINDOW_WIDTH - 2.0 * PAGE_PADDING - (COLUMNS as f32 - 1.0) * GRID_GAP) / COLUMNS as f32 - 2.0;
const THUMB_HEIGHT: f32 = CARD_WIDTH * 9.0 / 16.0;
const ICON_BUTTON: f32 = 24.0;
const ICON_BOX: f32 = 14.0;
const CONTROL_HOVER_BORDER: u32 = 0xFFFFFF2E;
const DANGER_HOVER_BORDER: u32 = 0xEF444447;
const MENU_WIDTH: f32 = 184.0;
const MENU_ESTIMATED_HEIGHT: f32 = 168.0;
/// Decoded covers kept in memory, LRU: ~230 KB each, so this bounds the gallery's idle RAM.
const PREVIEW_CACHE_LIMIT: usize = 64;
const PREVIEW_WORKERS: usize = 4;

const THUMB_CORNERS: Corners<Pixels> = Corners {
    top_left: px(RADIUS),
    top_right: px(RADIUS),
    bottom_right: px(0.0),
    bottom_left: px(0.0),
};

// ---- events -------------------------------------------------------------------------------

pub enum ClipsEvent {
    Selection(Vec<String>),
    Rename(String),
    Delete(Vec<String>),
    OpenTrimmer(ClipEntry),
    OpenPlayer(ClipEntry),
}

impl EventEmitter<ClipsEvent> for ClipsView {}

// ---- thumbnail state ----------------------------------------------------------------------

enum ThumbState {
    Loading,
    Ready {
        render_image: Option<Arc<RenderImage>>,
        preview: ClipPreview,
    },
    Failed,
}

enum Fetched {
    Ready {
        render_image: Option<Arc<RenderImage>>,
        preview: ClipPreview,
    },
    Failed,
}

fn clip_key(clip: &ClipEntry) -> String {
    format!("{}|{}", clip.path, clip.modified_ms)
}

// ---- view ---------------------------------------------------------------------------------

struct OpenMenu {
    at: Point<Pixels>,
    path: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    Busy,
    DeleteSelected,
    ClearSelection,
    Trim,
    CopyFile,
    CopyLink,
    Share,
    Reveal,
    Rename,
    Delete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipIcon {
    Trim,
    Reveal,
    Rename,
    Delete,
}

impl ClipIcon {
    const ALL: [ClipIcon; 4] = [
        ClipIcon::Trim,
        ClipIcon::Reveal,
        ClipIcon::Rename,
        ClipIcon::Delete,
    ];

    fn slug(self) -> &'static str {
        match self {
            ClipIcon::Trim => "trim",
            ClipIcon::Reveal => "reveal",
            ClipIcon::Rename => "rename",
            ClipIcon::Delete => "delete",
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            ClipIcon::Trim => "Trim",
            ClipIcon::Reveal => "Reveal in Explorer",
            ClipIcon::Rename => "Rename",
            ClipIcon::Delete => "Delete",
        }
    }
}

/// Snapshot pushed into the gallery by the shell whenever the clip list changes.
pub struct ClipsSync<'a> {
    pub clips: &'a [ClipEntry],
    pub selected: &'a [String],
    pub select_mode: bool,
    pub share_configured: bool,
    pub hotkey_label: &'a str,
}

/// Whether the gallery window is showing: a hidden gallery fetches and keeps no previews.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GalleryVisibility {
    Visible,
    Hidden,
}

impl GalleryVisibility {
    fn is_visible(self) -> bool {
        self == Self::Visible
    }
}

pub struct ClipsView {
    core: SharedApp,
    focus: FocusHandle,
    clips: Vec<ClipEntry>,
    /// Pre-computed per-clip cache keys and ref-counted paths so `render` allocates nothing.
    clip_keys: Vec<String>,
    clip_paths: Vec<SharedString>,
    selected: Vec<String>,
    selected_set: HashSet<String>,
    select_mode: bool,
    share_configured: bool,
    anchor: Option<usize>,
    thumbs: HashMap<String, ThumbState>,
    thumb_order: VecDeque<String>,
    stale_images: Vec<Arc<RenderImage>>,
    inflight: usize,
    menu: Option<OpenMenu>,
    copied: Option<(String, Instant)>,
    busy: Vec<String>,
    icon_hover: Option<(SharedString, ClipIcon)>,
    /// Clip whose thumbnail is under the cursor, so it can show its play badge.
    thumb_hover: Option<SharedString>,
    bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    content_height: Rc<Cell<f32>>,
    /// Scroll position of the gallery, used to bound which previews are decoded eagerly.
    scroll: ScrollHandle,
    /// Hidden while the window sits in the tray: previews are not fetched or kept.
    visibility: GalleryVisibility,
    /// Live hotkey label for the empty state, pushed by the shell instead of locking the runtime.
    hotkey_label: SharedString,
}

impl ClipsView {
    pub fn new(core: SharedApp, cx: &mut Context<Self>) -> Self {
        Self {
            core,
            focus: cx.focus_handle(),
            clips: Vec::new(),
            clip_keys: Vec::new(),
            clip_paths: Vec::new(),
            selected: Vec::new(),
            selected_set: HashSet::new(),
            select_mode: false,
            share_configured: false,
            anchor: None,
            thumbs: HashMap::new(),
            thumb_order: VecDeque::new(),
            stale_images: Vec::new(),
            inflight: 0,
            menu: None,
            copied: None,
            busy: Vec::new(),
            icon_hover: None,
            thumb_hover: None,
            bounds: Rc::new(RefCell::new(None)),
            content_height: Rc::new(Cell::new(0.0)),
            scroll: ScrollHandle::new(),
            visibility: GalleryVisibility::Visible,
            hotkey_label: SharedString::default(),
        }
    }

    pub fn page_height(&self) -> f32 {
        let measured = self.content_height.get();
        if measured <= 0.0 {
            return 0.0;
        }
        let rows = self.clips.len().div_ceil(COLUMNS);
        let page = measured + 2.0 * PAGE_PADDING;
        if rows <= MAX_ROWS {
            return page;
        }
        let row = (measured - (rows - 1) as f32 * GRID_GAP) / rows as f32;
        row * MAX_ROWS as f32 + (MAX_ROWS - 1) as f32 * GRID_GAP + 2.0 * PAGE_PADDING
    }

    pub fn sync(&mut self, sync: ClipsSync<'_>) {
        let ClipsSync { clips, selected, select_mode, share_configured, hotkey_label } = sync;
        if self.hotkey_label.as_ref() != hotkey_label {
            self.hotkey_label = SharedString::from(hotkey_label.to_owned());
        }
        let stale = self.clips.len() != clips.len()
            || self.clips.iter().zip(clips).any(|(a, b)| {
                a.path != b.path
                    || a.display_name != b.display_name
                    || a.size_bytes != b.size_bytes
                    || a.modified_ms != b.modified_ms
                    || a.uploaded_url != b.uploaded_url
                    || a.uploading != b.uploading
                    || a.duration_ms != b.duration_ms
                    || a.height != b.height
            });
        if stale {
            self.clips = clips.to_vec();
            self.clip_keys = self.clips.iter().map(clip_key).collect();
            self.clip_paths = self
                .clips
                .iter()
                .map(|c| SharedString::from(c.path.clone()))
                .collect();
            self.prune_thumbs();
        }
        if self.selected.as_slice() != selected {
            self.selected = selected.to_vec();
            self.selected_set = self.selected.iter().cloned().collect();
        }
        self.select_mode = select_mode;
        self.share_configured = share_configured;
    }

    fn prune_thumbs(&mut self) {
        let live: HashSet<&str> = self.clip_keys.iter().map(String::as_str).collect();
        let mut stale = Vec::new();
        self.thumbs.retain(|key, state| {
            let keep = live.contains(key.as_str());
            if !keep {
                if let ThumbState::Ready { render_image, .. } = state {
                    stale.extend(render_image.take());
                }
            }
            keep
        });
        self.stale_images.append(&mut stale);
        self.thumb_order.retain(|key| live.contains(key.as_str()));
    }

    // ---- preview pipeline -----------------------------------------------------------------

    fn remember(&mut self, key: String, state: ThumbState) {
        self.thumb_order.retain(|existing| existing != &key);
        self.thumb_order.push_back(key.clone());
        if let Some(replaced) = self.thumbs.insert(key, state) {
            self.retire(replaced);
        }
        while self.thumb_order.len() > PREVIEW_CACHE_LIMIT {
            if let Some(oldest) = self.thumb_order.pop_front() {
                if let Some(evicted) = self.thumbs.remove(&oldest) {
                    self.retire(evicted);
                }
            }
        }
    }

    fn retire(&mut self, state: ThumbState) {
        if let ThumbState::Ready {
            render_image: Some(image),
            ..
        } = state
        {
            self.stale_images.push(image);
        }
    }

    /// Keeps [`PREVIEW_WORKERS`] background fetches in flight for the clips around the viewport.
    /// Decoding every clip in the folder would burn GPU and RAM for thumbnails nobody can see.
    fn pump_previews(&mut self, cx: &mut Context<Self>) {
        if !self.visibility.is_visible() {
            return;
        }
        while self.inflight < PREVIEW_WORKERS {
            let Some((key, path)) = self.next_missing() else {
                return;
            };
            self.remember(key.clone(), ThumbState::Loading);
            self.inflight += 1;
            let core = self.core.clone();
            spawn_bg(
                cx,
                move || fetch_preview(&core, &path),
                move |this, fetched, cx| this.finish_preview(key, fetched, cx),
            );
        }
    }

    /// Clip indexes worth decoding: the rows on screen plus one row of margin on each side.
    fn visible_range(&self) -> std::ops::Range<usize> {
        let count = self.clips.len();
        let rows = count.div_ceil(COLUMNS);
        let measured = self.content_height.get();
        if rows <= MAX_ROWS || measured <= 0.0 {
            // Everything fits (or nothing is measured yet): start from the top.
            return 0..count.min(MAX_ROWS * COLUMNS);
        }
        let pitch = ((measured + GRID_GAP) / rows as f32).max(1.0);
        let offset = (-f32::from(self.scroll.offset().y)).max(0.0);
        let viewport = self
            .bounds
            .borrow()
            .map(|b| f32::from(b.size.height))
            .unwrap_or(THUMB_HEIGHT * MAX_ROWS as f32);
        let first = (offset / pitch) as usize;
        let span = (viewport / pitch).ceil() as usize + 1;
        let start = first.saturating_sub(1) * COLUMNS;
        let end = (first + span + 1) * COLUMNS;
        start..end.min(count)
    }

    fn next_missing(&self) -> Option<(String, String)> {
        let range = self.visible_range();
        let (start, end) = (range.start.min(self.clips.len()), range.end.min(self.clips.len()));
        self.clips[start..end]
            .iter()
            .zip(&self.clip_keys[start..end])
            .find_map(|(clip, key)| {
                (!self.thumbs.contains_key(key)).then(|| (key.clone(), clip.path.clone()))
            })
    }

    fn finish_preview(&mut self, key: String, fetched: Fetched, cx: &mut Context<Self>) {
        self.inflight = self.inflight.saturating_sub(1);
        let state = match fetched {
            Fetched::Ready {
                render_image,
                preview,
            } => ThumbState::Ready {
                render_image,
                preview,
            },
            Fetched::Failed => ThumbState::Failed,
        };
        if !self.visibility.is_visible() {
            // The window went to the tray while this fetch was in flight: free the decoded
            // image instead of caching it for a gallery nobody is looking at.
            if let ThumbState::Ready {
                render_image: Some(image),
                ..
            } = state
            {
                cx.drop_image(image, None);
            }
            return;
        }
        self.remember(key, state);
        cx.notify();
    }

    /// Tray hide/show: a hidden gallery keeps no decoded covers and fetches no new ones.
    pub fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let visibility = if active { GalleryVisibility::Visible } else { GalleryVisibility::Hidden };
        if self.visibility == visibility {
            return;
        }
        self.visibility = visibility;
        if !active {
            for image in std::mem::take(&mut self.stale_images) {
                let _ = window.drop_image(image);
            }
            for (_, state) in self.thumbs.drain() {
                if let ThumbState::Ready {
                    render_image: Some(image),
                    ..
                } = state
                {
                    let _ = window.drop_image(image);
                }
            }
            self.thumb_order.clear();
            self.menu = None;
        } else {
            cx.notify();
        }
    }

    // ---- clip actions ---------------------------------------------------------------------

    fn clip(&self, path: &str) -> Option<&ClipEntry> {
        self.clips.iter().find(|clip| clip.path == path)
    }

    fn is_uploading(&self, clip: &ClipEntry) -> bool {
        clip.uploading || self.busy.contains(&clip.path)
    }

    fn copied_recently(&self, path: &str) -> bool {
        self.copied
            .as_ref()
            .is_some_and(|(copied, at)| copied == path && at.elapsed() < COPIED_FEEDBACK)
    }

    fn share_spec(&self, clip: &ClipEntry) -> (SharedString, ShareAction, bool) {
        share_spec(
            self.is_uploading(clip),
            self.share_configured,
            self.copied_recently(&clip.path),
            clip.uploaded_url.is_some(),
        )
    }

    fn run_share_action(&mut self, action: ShareAction, path: String, cx: &mut Context<Self>) {
        match action {
            ShareAction::Busy => {}
            ShareAction::CopyFile => self.copy_file(path, cx),
            ShareAction::CopyLink => {
                if let Some(url) = self.clip(&path).and_then(|clip| clip.uploaded_url.clone()) {
                    self.copy_link(&url, &path, cx);
                }
            }
            ShareAction::ShareLink => self.share(path, cx),
        }
    }

    fn copy_link(&mut self, url: &str, path: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
        self.copied = Some((path.to_string(), Instant::now()));
        cx.notify();
        let watched = path.to_string();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK).await;
            this.update(cx, |this, cx| {
                if this.copied.as_ref().is_some_and(|(p, _)| *p == watched) {
                    this.copied = None;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn copy_file(&mut self, path: String, cx: &mut Context<Self>) {
        let core = self.core.clone();
        spawn_bg(cx, move || core.copy_clip_file(&path), |_, result, _| {
            if let Err(e) = result {
                log(&format!("Couldn't copy the clip file: {e}"));
            }
        });
    }

    fn share(&mut self, path: String, cx: &mut Context<Self>) {
        if self.busy.contains(&path) {
            return;
        }
        self.busy.push(path.clone());
        cx.notify();
        let core = self.core.clone();
        let req_path = path.clone();
        spawn_bg(
            cx,
            move || core.share_clip(&req_path),
            move |this, result, cx| {
                this.busy.retain(|busy| *busy != path);
                match result {
                    Ok(shared) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(shared.url));
                        this.copied = Some((path, Instant::now()));
                    }
                    Err(e) => log(&format!("Couldn't share the clip: {e}")),
                }
                cx.notify();
            },
        );
    }

    fn reveal(&self, path: String) {
        if let Err(e) = self.core.reveal_clip(&path) {
            log(&format!("Couldn't reveal the clip: {e}"));
        }
    }

    fn icon_hovered(&self, path: &SharedString, icon: ClipIcon) -> bool {
        self.icon_hover
            .as_ref()
            .is_some_and(|(p, i)| p == path && *i == icon)
    }

    fn set_icon_hover(
        &mut self,
        path: &SharedString,
        icon: ClipIcon,
        over: bool,
        cx: &mut Context<Self>,
    ) {
        let next = if over {
            Some((path.clone(), icon))
        } else {
            self.icon_hover
                .clone()
                .filter(|(p, i)| p != path || *i != icon)
        };
        if self.icon_hover != next {
            self.icon_hover = next;
            cx.notify();
        }
    }

    fn thumb_hovered(&self, path: &SharedString) -> bool {
        self.thumb_hover.as_ref() == Some(path)
    }

    fn set_thumb_hover(&mut self, index: usize, over: bool, cx: &mut Context<Self>) {
        let path = self
            .clips
            .get(index)
            .map(|clip| SharedString::from(clip.path.clone()));
        let next = if over {
            path
        } else {
            self.thumb_hover
                .clone()
                .filter(|p| Some(p) != path.as_ref())
        };
        if self.thumb_hover != next {
            self.thumb_hover = next;
            cx.notify();
        }
    }

    // ---- selection ------------------------------------------------------------------------

    fn click_card(&mut self, index: usize, event: &ClickEvent, cx: &mut Context<Self>) {
        let modifiers = event.modifiers();
        let additive = modifiers.control || modifiers.platform;
        let range = modifiers.shift;
        if !(additive || range || self.select_mode) {
            return;
        }
        let Some(path) = self.clips.get(index).map(|clip| clip.path.clone()) else {
            return;
        };
        if range {
            let anchor = self.anchor.unwrap_or(index);
            let (first, last) = (anchor.min(index), anchor.max(index));
            self.selected = self.clips[first..=last]
                .iter()
                .map(|clip| clip.path.clone())
                .collect();
        } else if self.selected_set.contains(&path) {
            self.selected.retain(|picked| *picked != path);
            self.anchor = Some(index);
        } else {
            self.selected.push(path);
            self.anchor = Some(index);
        }
        self.selected_set = self.selected.iter().cloned().collect();
        cx.emit(ClipsEvent::Selection(self.selected.clone()));
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            return;
        }
        self.selected.clear();
        self.selected_set.clear();
        self.anchor = None;
        cx.emit(ClipsEvent::Selection(Vec::new()));
        cx.notify();
    }

    // ---- context menu ---------------------------------------------------------------------

    fn open_menu(
        &mut self,
        index: usize,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.clips.get(index).map(|clip| clip.path.clone()) else {
            return;
        };
        if !self.selected_set.contains(&path) {
            self.selected = vec![path.clone()];
            self.selected_set.clear();
            self.selected_set.insert(path.clone());
            self.anchor = Some(index);
            cx.emit(ClipsEvent::Selection(vec![path.clone()]));
        }
        self.menu = Some(OpenMenu { at, path });
        window.focus(&self.focus);
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    fn run_menu_action(&mut self, action: MenuAction, path: String, cx: &mut Context<Self>) {
        self.menu = None;
        match action {
            MenuAction::Busy => {}
            MenuAction::DeleteSelected => cx.emit(ClipsEvent::Delete(self.selected.clone())),
            MenuAction::ClearSelection => self.clear_selection(cx),
            MenuAction::Trim => match self.clip(&path).cloned() {
                Some(clip) => cx.emit(ClipsEvent::OpenTrimmer(clip)),
                None => log("That clip is no longer in the folder."),
            },
            MenuAction::CopyFile => self.copy_file(path, cx),
            MenuAction::CopyLink => {
                if let Some(url) = self.clip(&path).and_then(|clip| clip.uploaded_url.clone()) {
                    self.copy_link(&url, &path, cx);
                }
            }
            MenuAction::Share => self.share(path, cx),
            MenuAction::Reveal => self.reveal(path),
            MenuAction::Rename => cx.emit(ClipsEvent::Rename(path)),
            MenuAction::Delete => cx.emit(ClipsEvent::Delete(vec![path])),
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if event.keystroke.key != "escape" || self.menu.is_none() {
            return false;
        }
        self.close_menu(cx);
        true
    }

    fn menu_items(&self, path: &str) -> Vec<(MenuAction, SharedString, bool)> {
        if self.selected.len() > 1 {
            return vec![
                (
                    MenuAction::DeleteSelected,
                    format!("Delete {} selected", self.selected.len()).into(),
                    true,
                ),
                (MenuAction::ClearSelection, "Clear selection".into(), false),
            ];
        }
        let share = match self.clip(path) {
            Some(clip) if self.is_uploading(clip) => (MenuAction::Busy, "Uploading…".into(), false),
            _ if !self.share_configured => (MenuAction::CopyFile, "Copy file".into(), false),
            Some(clip) if clip.uploaded_url.is_some() => {
                (MenuAction::CopyLink, "Copy link".into(), false)
            }
            _ => (MenuAction::Share, "Share & copy link".into(), false),
        };
        vec![
            (MenuAction::Trim, "Trim clip".into(), false),
            share,
            (MenuAction::Reveal, "View in File Explorer".into(), false),
            (MenuAction::Rename, "Rename".into(), false),
        ]
    }

    fn menu_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let (mut x, mut y) = (f32::from(menu.at.x), f32::from(menu.at.y));
        if let Some(page) = *self.bounds.borrow() {
            x = (x - f32::from(page.origin.x))
                .clamp(0.0, (f32::from(page.size.width) - MENU_WIDTH - 4.0).max(0.0));
            y = (y - f32::from(page.origin.y)).clamp(
                0.0,
                (f32::from(page.size.height) - MENU_ESTIMATED_HEIGHT - 4.0).max(0.0),
            );
        }

        let path = SharedString::from(menu.path.clone());
        let list = div().flex().flex_col().gap(px(2.0)).children(
            self.menu_items(&menu.path)
                .into_iter()
                .enumerate()
                .map(|(index, (action, label, danger))| {
                    let path = path.clone();
                    menu_item(
                        SharedString::from(format!("clips-menu-{index}")),
                        label,
                        danger,
                        cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.run_menu_action(action, path.to_string(), cx);
                        }),
                    )
                }),
        );

        let delete_row = (self.selected.len() <= 1).then(|| {
            let path = path.clone();
            div()
                .child(div().h(px(1.0)).my(px(3.0)).bg(rgba(BORDER)))
                .child(menu_item(
                    SharedString::from("clips-menu-delete"),
                    SharedString::from("Delete"),
                    true,
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.run_menu_action(MenuAction::Delete, path.to_string(), cx);
                    }),
                ))
        });

        Some(
            div()
                .id("clips-menu-scrim")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.close_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.close_menu(cx);
                    }),
                )
                .child(
                    div()
                        .id("clips-menu")
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .w(px(MENU_WIDTH))
                        .flex()
                        .flex_col()
                        .p(px(4.0))
                        .rounded(px(RADIUS))
                        .bg(rgb(SURFACE))
                        .border_1()
                        .border_color(rgba(BORDER))
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down_out(
                            cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_menu(cx)),
                        )
                        .child(list)
                        .children(delete_row),
                )
                .into_any_element(),
        )
    }

    // ---- rendering ------------------------------------------------------------------------

    fn empty_state(&self) -> AnyElement {
        let core = self.core.clone();
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_2()
            .child(div().text_size(px(26.0)).text_color(rgb(MUTED)).child("▦"))
            .child(
                div()
                    .text_size(px(FS_MD))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT))
                    .child("No clips yet"),
            )
            .child(
                div()
                    .text_size(px(FS_SM))
                    .text_color(rgb(MUTED))
                    .child(format!(
                        "Press {} while playing to save a clip.",
                        self.hotkey_label
                    )),
            )
            .child(button(
                "btn-clips-empty-folder",
                "Open clips folder",
                ButtonVariant::Ghost,
                ButtonSize::Regular,
                false,
                move |_, _, _| core.open_folder(),
            ))
            .child(measure_height(self.content_height.clone()))
            .into_any_element()
    }

    fn thumb(&self, clip: &ClipEntry, state: Option<&ThumbState>) -> AnyElement {
        let (image, duration) = match state {
            Some(ThumbState::Ready {
                render_image,
                preview,
            }) => (
                render_image.clone(),
                preview.duration_ms.or(clip.duration_ms),
            ),
            _ => (None, clip.duration_ms),
        };

        let body: AnyElement = if let Some(image) = image {
            fitted_image(image, THUMB_CORNERS, true)
        } else {
            let label = match state {
                Some(ThumbState::Failed) | Some(ThumbState::Ready { .. }) => "No preview",
                _ => "Loading…",
            };
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_2()
                .text_size(px(FS_SM))
                .text_color(rgb(MUTED))
                .child(label)
                .into_any_element()
        };

        let badge = duration.map(|ms| {
            div()
                .absolute()
                .right(px(6.0))
                .bottom(px(6.0))
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(3.0))
                .bg(rgba(0x09090BE0))
                .text_size(px(FS_CAP))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(TEXT))
                .child(fmt_secs((ms / 1000) as u32))
        });

        div()
            .relative()
            .flex_shrink_0()
            .w_full()
            .h(px(THUMB_HEIGHT))
            .rounded_t(px(RADIUS))
            .bg(rgb(SURFACE_DEEP))
            .overflow_hidden()
            .cursor_pointer()
            .child(body)
            .children(badge)
            .into_any_element()
    }

    fn meta_text(clip: &ClipEntry, state: Option<&ThumbState>) -> String {
        let preview_height = match state {
            Some(ThumbState::Ready { preview, .. }) => preview.height,
            _ => None,
        };
        let mut out = format_bytes(clip.size_bytes);
        if let Some(height) = preview_height.or(clip.height) {
            let height = if height == 1088 { 1080 } else { height };
            out.push_str(&format!(" · {height}p"));
        }
        if let Some(date) = short_date(&clip.stem) {
            out.push_str(" · ");
            out.push_str(&date);
        }
        out
    }

    fn card(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let clip = &self.clips[index];
        let path = &self.clip_paths[index];
        let thumb_state = self.thumbs.get(&self.clip_keys[index]);
        let selected = self.selected_set.contains(clip.path.as_str());
        let (share_label, share_action, share_disabled) = self.share_spec(clip);

        let share = {
            let path = path.clone();
            share_button(
                SharedString::from(format!("clips-share-{index}")),
                share_label,
                share_disabled,
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.run_share_action(share_action, path.to_string(), cx);
                }),
            )
        };

        let mut actions = div().flex().items_center().gap_1().mt(px(3.0)).child(share);
        for icon in ClipIcon::ALL {
            let hover_path = path.clone();
            let click_path = path.clone();
            actions = actions.child(icon_button(
                SharedString::from(format!("clips-{}-{index}", icon.slug())),
                icon,
                self.icon_hovered(path, icon),
                icon.tooltip(),
                cx.listener(move |this, over: &bool, _, cx| {
                    this.set_icon_hover(&hover_path, icon, *over, cx);
                }),
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    match icon {
                        ClipIcon::Trim => {
                            if let Some(entry) = this.clip(click_path.as_ref()).cloned() {
                                cx.emit(ClipsEvent::OpenTrimmer(entry));
                            }
                        }
                        ClipIcon::Reveal => this.reveal(click_path.to_string()),
                        ClipIcon::Rename => cx.emit(ClipsEvent::Rename(click_path.to_string())),
                        ClipIcon::Delete => {
                            cx.emit(ClipsEvent::Delete(vec![click_path.to_string()]))
                        }
                    }
                }),
            ));
        }

        let body = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px_2()
            .pt_1p5()
            .pb_2()
            .child(
                div()
                    .truncate()
                    .text_size(px(FS_MD))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT))
                    .child(clip.display_name.clone()),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(FS_SM))
                    .text_color(rgb(MUTED))
                    .child(Self::meta_text(clip, thumb_state)),
            )
            .child(actions);

        // The thumbnail is the player's entry point: a click opens the overlay instead of
        // selecting the card, while selection mode still gets the plain card click.
        let hovered = !self.select_mode && self.thumb_hovered(path);
        let thumb = div()
            .id(ElementId::Name(SharedString::from(format!(
                "clips-thumb-{index}"
            ))))
            .relative()
            .flex_shrink_0()
            .w_full()
            .h(px(THUMB_HEIGHT))
            .cursor_pointer()
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                this.set_thumb_hover(index, *over, cx);
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let modifiers = event.modifiers();
                if this.select_mode
                    || modifiers.control
                    || modifiers.platform
                    || modifiers.shift
                {
                    return;
                }
                cx.stop_propagation();
                if let Some(entry) = this.clips.get(index).cloned() {
                    cx.emit(ClipsEvent::OpenPlayer(entry));
                }
            }))
            .child(self.thumb(clip, thumb_state))
            .children(hovered.then(|| {
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgba(0x09090B4D))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(40.0))
                            .rounded_full()
                            .bg(rgba(0x09090BC0))
                            .border_1()
                            .border_color(rgba(BORDER))
                            .text_size(px(FS_TITLE))
                            .text_color(rgb(TEXT))
                            .child("▶"),
                    )
            }));

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "clips-card-{index}"
            ))))
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.0))
            .rounded(px(RADIUS))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(if selected { rgb(ACCENT) } else { rgba(BORDER) })
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.click_card(index, event, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu(index, event.position, window, cx);
                }),
            )
            .child(thumb)
            .child(body)
            .into_any_element()
    }
}

// ---- helpers ------------------------------------------------------------------------------

fn fetch_preview(core: &SharedApp, path: &str) -> Fetched {
    let Ok((png, preview)) = core.get_clip_preview(path) else {
        return Fetched::Failed;
    };
    let render_image = png.as_deref().and_then(decode_cover);
    Fetched::Ready {
        render_image,
        preview,
    }
}

/// Decodes a cached cover PNG straight into a BGRA `RenderImage` (Windows DXGI expects BGRA).
fn decode_cover(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let mut decoder = png::Decoder::new(bytes);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut raw = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut raw).ok()?;
    let data = &raw[..frame.buffer_size()];
    let (w, h) = (frame.width, frame.height);
    let pixel_count = (w as usize).checked_mul(h as usize)?;
    let mut bgra = Vec::with_capacity(pixel_count.checked_mul(4)?);
    match frame.color_type {
        png::ColorType::Rgb => {
            for px in data.as_chunks::<3>().0 {
                bgra.extend_from_slice(&[px[2], px[1], px[0], 0xFF]);
            }
        }
        png::ColorType::Rgba => {
            for px in data.as_chunks::<4>().0 {
                bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        png::ColorType::Grayscale => {
            for &v in data {
                bgra.extend_from_slice(&[v, v, v, 0xFF]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in data.as_chunks::<2>().0 {
                bgra.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Indexed => return None,
    }
    bgra_to_render_image(w, h, bgra)
}

/// `clip_2026-11-15_23-38-30` keeps the recording date in its name; renamed clips omit it.
pub(crate) fn short_date(stem: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let rest = stem
        .strip_prefix("clip_")
        .or_else(|| stem.strip_prefix("Clippy_"))?;
    let mut parts = rest.split('_').next()?.split('-');
    let _year = parts.next()?;
    let month: usize = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    Some(format!("{} {day}", MONTHS.get(month.checked_sub(1)?)?))
}

fn share_button(
    id: SharedString,
    label: impl Into<SharedString>,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let el = div()
        .id(ElementId::Name(id))
        .flex()
        .items_center()
        .justify_center()
        .flex_1()
        .min_w(px(0.0))
        .h(px(ICON_BUTTON))
        .px(px(10.0))
        .rounded(px(RADIUS))
        .text_size(px(FS_SM))
        .font_weight(FontWeight::MEDIUM)
        .bg(rgb(CONTROL))
        .border_1()
        .border_color(rgba(BORDER))
        .text_color(rgb(TEXT))
        .child(label.into());

    if disabled {
        return el.opacity(0.45).cursor_not_allowed().into_any_element();
    }

    el.hover(|style| style.bg(rgb(CONTROL_HOVER)).text_color(rgb(TEXT)))
        .cursor_pointer()
        .on_click(on_click)
        .into_any_element()
}

fn icon_button(
    id: SharedString,
    icon: ClipIcon,
    active: bool,
    tip: &'static str,
    on_hover: impl Fn(&bool, &mut Window, &mut App) + 'static,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let danger = icon == ClipIcon::Delete;
    let color = if danger {
        DANGER
    } else if active {
        TEXT
    } else {
        MUTED
    };
    div()
        .id(ElementId::Name(id))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(ICON_BUTTON))
        .rounded(px(RADIUS))
        .bg(rgb(CONTROL))
        .border_1()
        .border_color(rgba(BORDER))
        .when(danger, |el| {
            el.hover(|s| {
                s.bg(rgba(DANGER_HOVER))
                    .border_color(rgba(DANGER_HOVER_BORDER))
            })
        })
        .when(!danger, |el| {
            el.hover(|s| {
                s.bg(rgb(CONTROL_HOVER))
                    .border_color(rgba(CONTROL_HOVER_BORDER))
            })
        })
        .child(icon_element(icon, rgb(color)))
        .tooltip(move |_, cx| cx.new(|_| IconTooltip::new(tip)).into())
        .on_hover(on_hover)
        .cursor_pointer()
        .on_click(on_click)
        .into_any_element()
}

fn icon_element(icon: ClipIcon, color: Rgba) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let mut p = IconPath::new(bounds.origin, ICON_BOX);
            match icon {
                ClipIcon::Trim => {
                    p.circle(3.6, 12.4, 1.6);
                    p.circle(12.4, 12.4, 1.6);
                    p.mv(4.7, 11.3);
                    p.ln(12.8, 2.0);
                    p.mv(11.3, 11.3);
                    p.ln(3.2, 2.0);
                }
                ClipIcon::Reveal => {
                    p.mv(1.8, 12.6);
                    p.ln(1.8, 4.6);
                    p.quad(2.7, 3.7, 1.8, 3.7);
                    p.ln(5.8, 3.7);
                    p.ln(7.2, 5.4);
                    p.ln(12.6, 5.4);
                    p.quad(13.5, 6.3, 13.5, 5.4);
                    p.ln(13.5, 12.6);
                    p.quad(12.6, 13.5, 13.5, 13.5);
                    p.ln(2.7, 13.5);
                    p.quad(1.8, 12.6, 1.8, 13.5);
                    p.close();
                }
                ClipIcon::Rename => {
                    p.mv(11.1, 2.6);
                    p.ln(13.4, 4.9);
                    p.ln(5.4, 12.9);
                    p.ln(3.1, 12.9);
                    p.ln(3.1, 10.6);
                    p.close();
                    p.mv(9.4, 4.3);
                    p.ln(11.7, 6.6);
                }
                ClipIcon::Delete => {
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
            }
            p.paint(window, color);
        },
    )
    .w(px(ICON_BOX))
    .h(px(ICON_BOX))
    .into_any_element()
}

fn menu_item(
    id: SharedString,
    label: impl Into<SharedString>,
    danger: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(ElementId::Name(id))
        .flex()
        .items_center()
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(3.0))
        .text_size(px(FS_MD))
        .text_color(rgb(if danger { DANGER } else { TEXT }))
        .cursor_pointer()
        .hover(move |style| {
            if danger {
                style.bg(rgba(DANGER_HOVER))
            } else {
                style.bg(rgb(CONTROL_HOVER))
            }
        })
        .child(label.into())
        .on_click(on_click)
        .into_any_element()
}

impl Render for ClipsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in std::mem::take(&mut self.stale_images) {
            let _ = window.drop_image(image);
        }

        self.pump_previews(cx);

        let content: AnyElement = if self.clips.is_empty() {
            self.empty_state()
        } else {
            let count = self.clips.len();
            let rows = (0..count).step_by(COLUMNS).map(|start| {
                let end = (start + COLUMNS).min(count);
                div()
                    .flex()
                    .items_start()
                    .gap(px(GRID_GAP))
                    .children((start..end).map(|i| self.card(i, cx)))
                    .children((end..start + COLUMNS).map(|_| div().flex_1().min_w(px(0.0))))
            });
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(px(GRID_GAP))
                .children(rows)
                .child(measure_height(self.content_height.clone()))
                .into_any_element()
        };

        let scroll = div()
            .id("clips-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p(px(PAGE_PADDING))
            .when(self.clips.is_empty(), |el| {
                el.flex().items_center().justify_center()
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.clear_selection(cx)))
            .child(content);

        let bounds = self.bounds.clone();
        div()
            .id("clips-view")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.on_key(event, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(
                canvas(
                    move |page_bounds, _, _| *bounds.borrow_mut() = Some(page_bounds),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(scroll)
            .children(self.menu_overlay(cx))
    }
}
