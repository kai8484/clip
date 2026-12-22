use crate::{
    icons::Icon,
    modals::ConfirmAction,
    share::{self, ShareAction},
    shell::{button, label, ShellView},
    theme::*,
    widgets::{self, Button::*},
};
use clip::app::clips::{ClipEntry, ClipUploadStateEvent};
use rune::{col, el, row, Color as C, El, Pixels, ScrollPos, ScrollSpec, Tx};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

const GALLERY: &rune::Icon = &rune::Icon {
    name: "Gallery",
    view: 24.,
    body: r#"<path fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round" d="M4 3h16q2 0 2 2v14q0 2-2 2H4q-2 0-2-2V5q0-2 2-2ZM2 17l6-6 5 5 3-3 6 6M17 8a2 2 0 1 1-4 0 2 2 0 1 1 4 0Z"/>"#,
};

/// Human-readable binary size shared by the gallery cards and toolbar summary.
pub(crate) fn fmt_size(bytes: u64) -> String {
    const MB: f64 = 1024. * 1024.;
    let mb = bytes as f64 / MB;
    if mb >= 1024. {
        format!("{:.2} GB", mb / 1024.)
    } else if mb >= 100. {
        format!("{mb:.0} MB")
    } else {
        format!("{mb:.1} MB")
    }
}

enum Preview {
    Loading,
    Ready(Pixels),
    Failed,
}
#[derive(Default)]
pub struct ClipsView {
    pub version: u64,
    pub items: Vec<ClipEntry>,
    pub selected: HashSet<String>,
    pub selecting: bool,
    pub menu: Option<(String, f32, f32)>,
    anchor: Option<usize>,
    previews: HashMap<String, Preview>,
    order: VecDeque<String>,
    visible: HashSet<String>,
    workers: usize,
    copied: Option<(String, std::time::Instant)>,
    /// Gallery scroll offset captured while no clip view covers the page.
    scroll_y: f32,
    /// Set when a clip view closes so the still-mounted gallery restores `scroll_y`.
    pub(crate) restore_scroll: bool,
}
pub(crate) fn key(c: &ClipEntry) -> String {
    let mut key = String::with_capacity(c.path.len() + 32);
    write!(key, "{}:{}:{}", c.path, c.modified_ms, c.size_bytes).unwrap();
    key
}
impl ClipsView {
    pub fn headless(dir: &std::path::Path) -> Self {
        use clip::app::clips::ShareSnapshot;
        let library = ShareSnapshot {
            configured: false,
            base_url: String::new(),
            share_url: String::new(),
            share_key: String::new(),
            thumbs: Default::default(),
            shares: clip::share::ShareStore::load(clip::log::app_dir().join("shares.json")),
            uploads: Default::default(),
        };
        let mut gallery = Self { items: library.scan_clips(dir), ..Self::default() };
        // Decode the first two rows concurrently, with at most three readers at a time.
        let count = gallery.items.len().min(6);
        for cards in gallery.items[..count].chunks_mut(3) {
            std::thread::scope(|scope| {
                let thumbs = &library.thumbs;
                let jobs: Vec<_> = cards.iter_mut().map(|c| {
                    scope.spawn(move || (key(c), Self::still(c, thumbs)))
                }).collect();
                for job in jobs {
                    let (key, preview) = job.join().expect("thumbnail worker");
                    gallery.order.push_back(key.clone());
                    gallery.version += 1;
                    gallery.previews.insert(key, preview);
                }
            });
        }
        gallery
    }

    fn still(c: &mut ClipEntry, thumbs: &clip::app::clips::ThumbStore) -> Preview {
        clip::app::clips::read_clip_thumb(c.path.as_ref(), thumbs)
            .ok()
            .and_then(|(png, meta)| {
                c.duration_ms = Some(meta.duration_ms);
                c.height = Some(meta.height);
                let img = image::load_from_memory_with_format(&png?, image::ImageFormat::Png).ok()?.into_rgba8();
                Some(Preview::Ready(Pixels::from_rgba(img.width(), img.height(), img.into_raw())))
            })
            .unwrap_or(Preview::Failed)
    }

    pub fn replace(&mut self, mut items: Vec<ClipEntry>) {
        if !self.selected.is_empty() {
            let paths: HashSet<_> = items.iter().map(|c| c.path.as_str()).collect();
            self.selected.retain(|p| paths.contains(p.as_str()));
        }
        self.anchor = None;
        self.menu = None;
        let keys: HashSet<_> = items.iter().map(key).collect();
        self.visible.retain(|k| keys.contains(k));
        self.order.retain(|k| keys.contains(k));
        self.previews.retain(|k, _| keys.contains(k));
        let old: HashMap<_, _> = self.items.iter().map(|c| (c.path.as_str(), c)).collect();
        for c in &mut items {
            if let Some(prev) = old.get(c.path.as_str()).filter(|prev| {
                prev.modified_ms == c.modified_ms && prev.size_bytes == c.size_bytes
            }) {
                c.height = c.height.or(prev.height);
                c.duration_ms = c.duration_ms.or(prev.duration_ms)
            }
        }
        self.version += 1;
        self.items = items;
    }
    /// Applies an upload state event and reports whether the clip just finished uploading to R2.
    pub fn upload(&mut self, event: ClipUploadStateEvent) -> bool {
        let uploaded = !event.uploading && event.uploaded_url.is_some();
        if let Some(c) = self.items.iter_mut().find(|c| c.path == event.path) {
            self.version += 1;
            c.uploading = event.uploading;
            c.uploaded_url = event.uploaded_url
        }
        uploaded
    }
    pub fn clear(&mut self) {
        self.version += 1;
        self.selected.clear();
        self.selecting = false;
        self.anchor = None;
        self.menu = None
    }
    pub fn select_all(&mut self) {
        self.version += 1;
        self.selecting = true;
        self.selected = self.items.iter().map(|c| c.path.clone()).collect()
    }
    pub fn toggle_all(&mut self) {
        if self.selected.len() == self.items.len() {
            self.version += 1;
            self.selected.clear();
            self.anchor = None
        } else {
            self.select_all()
        }
    }
    pub fn target(&self) -> Option<ClipEntry> {
        if self.selected.len() != 1 {
            return None;
        }
        self.items
            .iter()
            .find(|c| self.selected.contains(&c.path))
            .cloned()
    }
    fn select(&mut self, i: usize, shift: bool) {
        self.version += 1;
        self.selecting = true;
        if shift {
            let a = self.anchor.unwrap_or(i);
            self.selected.extend(
                self.items[a.min(i)..=a.max(i)]
                    .iter()
                    .map(|c| c.path.clone()),
            )
        } else {
            let p = self.items[i].path.clone();
            if !self.selected.remove(&p) {
                self.selected.insert(p);
            }
            self.anchor = Some(i)
        }
    }
}
impl ShellView {
    fn pump(&mut self) {
        while self.clips.workers < 3 {
            let g = &mut self.clips;
            let Some(k) = g
                .visible
                .iter()
                .find(|k| !g.previews.contains_key(*k))
                .cloned()
            else {
                break;
            };
            let Some(index) = g.items.iter().position(|c| key(c) == k) else {
                g.visible.remove(&k);
                continue;
            };
            // Keep two screens of decoded covers, always protecting visible cards.
            if g.previews.len() >= 24.max(g.visible.len()) {
                let Some(i) = g.order.iter().position(|p| !g.visible.contains(p)) else {
                    break;
                };
                if let Some(p) = g.order.remove(i) {
                    g.version += 1;
                    g.previews.remove(&p);
                }
            }
            if self.core.is_none() {
                let preview = ClipsView::still(&mut g.items[index], &Default::default());
                g.order.push_back(k.clone());
                g.version += 1;
                g.previews.insert(k, preview);
                continue;
            }
            let path = g.items[index].path.clone();
            g.workers += 1;
            g.version += 1;
            g.previews.insert(k.clone(), Preview::Loading);
            self.background(
                move |core| {
                    let (png, meta) = core.get_clip_preview(&path).ok()?;
                    let image = png
                        .as_deref()
                        .and_then(|bytes| {
                            image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()
                        })
                        .map(|i| i.into_rgba8());
                    Some((image, meta))
                },
                move |s, result| {
                    let g = &mut s.clips;
                    g.workers -= 1;
                    if let Some(c) = g.items.iter_mut().find(|c| key(c) == k) {
                        let image = result.and_then(|(img, meta)| {
                            c.duration_ms = meta.duration_ms.or(c.duration_ms);
                            c.height = meta.height.or(c.height);
                            img
                        });
                        g.version += 1;
                        g.previews.insert(
                            k.clone(),
                            image.map_or(Preview::Failed, |i| {
                                Preview::Ready(Pixels::from_rgba(
                                    i.width(),
                                    i.height(),
                                    i.into_raw(),
                                ))
                            }),
                        );
                        g.order.push_back(k);
                    }
                    s.pump()
                },
            )
        }
    }
    pub fn delete_selected(&mut self) {
        self.clips.menu = None;
        if !self.clips.selected.is_empty() {
            self.confirm_delete(self.clips.selected.iter().cloned().collect())
        }
    }
    fn confirm_delete(&mut self, paths: Vec<String>) {
        let paths_set: HashSet<_> = paths.iter().map(String::as_str).collect();
        let shared = self
            .clips
            .items
            .iter()
            .filter(|c| c.uploaded_url.is_some() && paths_set.contains(c.path.as_str()))
            .count();
        self.confirm(ConfirmAction::Delete { paths, shared })
    }
    pub(crate) fn share_spec(&self, c: &ClipEntry) -> (&'static str, Option<ShareAction>) {
        share::share_spec(
            c.uploading,
            self.config
                .as_ref()
                .is_some_and(|cfg| !cfg.share_url.trim().is_empty() && cfg.has_share_key()),
            self.clips
                .copied
                .as_ref()
                .is_some_and(|(p, _)| *p == c.path),
            c.uploaded_url.is_some(),
        )
    }
    fn share_clip(&mut self, c: ClipEntry) {
        let Some(action) = self.share_spec(&c).1 else {
            return;
        };
        let path = c.path.clone();
        self.clip_job(
            move |core| match action {
                ShareAction::CopyFile => core.copy_clip_file(&c.path),
                ShareAction::CopyLink => clip::share::copy_to_clipboard(
                    c.uploaded_url
                        .as_deref()
                        .ok_or_else(|| "Link unavailable".to_string())?,
                )
                .map_err(|e| e.to_string()),
                ShareAction::ShareLink => core.share_clip(&c.path).and_then(|r| {
                    if r.copied {
                        Ok(())
                    } else {
                        Err("Could not copy the link".into())
                    }
                }),
            },
            move |s, result| {
                if let Err(e) = result {
                    s.error = Some(e)
                } else if action != ShareAction::CopyFile {
                    let token = (path, std::time::Instant::now());
                    s.clips.version += 1;
                    s.clips.copied = Some(token.clone());
                    s.background(
                        |_| std::thread::sleep(share::COPIED_FEEDBACK),
                        move |s, _| {
                            if s.clips.copied.as_ref() == Some(&token) {
                                s.clips.version += 1;
                                s.clips.copied = None
                            }
                        },
                    )
                }
            },
        )
    }
    fn action(&mut self, path: &str, icon: Icon, tx: &mut Tx) {
        self.clips.menu = None;
        let Some(c) = self.clips.items.iter().find(|c| c.path == path).cloned() else {
            return;
        };
        if matches!(icon, Icon::Edit | Icon::Delete) {
            self.close_media();
        }
        match icon {
            Icon::Cut => self.open_trim(c),
            Icon::Edit => self.rename(c, tx),
            Icon::Delete => self.confirm_delete(vec![c.path]),
            Icon::FolderOpen => {
                if let Some(core) = &self.core {
                    self.error = core.reveal_clip(path).err()
                }
            }
            Icon::Share => self.share_clip(c),
            _ => {}
        }
    }
    pub(crate) fn action_button(&self, c: &ClipEntry, icon: Icon, title: &str, wide: bool) -> El {
        let path = c.path.clone();
        let mut b = row()
            .role("button")
            .center()
            .h(24.)
            .border(1., rgba(BORDER))
            .radius(4.)
            .fill(C::srgb(CONTROL))
            .gap(6.);
        b = if wide {
            b.px(8.).child(label(title))
        } else {
            b.w(24.).hover_group().child(
                icon.render(15., if icon == Icon::Delete { DANGER } else { MUTED })
                    .group_color(C::srgb(if icon == Icon::Delete {
                        DANGER
                    } else if self.media.viewer().is_some() {
                        MUTED
                    } else {
                        TEXT
                    })),
            )
        };
        if icon != Icon::Share || !c.uploading {
            b = if icon == Icon::Delete {
                b.hover_fill(rgba(DANGER_HOVER))
                    .hover_border(rgba(0xEF444447))
            } else if wide {
                b.hover_fill(C::srgb(CONTROL_HOVER))
            } else {
                b.hover_fill(C::srgb(CONTROL_HOVER))
                    .hover_border(rgba(0xFFFFFF2E))
            };
            b = b
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut Self, tx: &mut Tx| s.action(&path, icon, tx))
        } else {
            b = b.cursor(rune::Cursor::NotAllowed).opacity(0.45);
        }
        widgets::tooltip(b, title)
    }
    fn card(&self, c: &ClipEntry, w: f32) -> El {
        let g = &self.clips;
        let outer_width = w;
        let w = w - 2.;
        let h = w * 9. / 16.;
        let k = key(c);
        let p = c.path.clone();
        let selected = g.selected.contains(&p);
        let mut thumb = el().size(w, h).center().fill(C::srgb(SURFACE_DEEP));
        thumb = match g.previews.get(&k) {
            Some(Preview::Ready(img)) => thumb.pixels(img),
            Some(Preview::Failed) => {
                thumb.child(label("Preview unavailable").color(C::srgb(MUTED)))
            }
            _ => thumb.child(label("Loading…").color(C::srgb(MUTED))),
        };
        if !g.selecting {
            thumb = thumb
                .hover_group()
                .child(el().absolute(0., 0.).size(w, h).group_opacity(0., 1.).fill(rgba(0x09090B4D)))
                .child(
                    el().absolute(w / 2. - 20., h / 2. - 20.)
                        .group_opacity(0., 1.)
                        .size(40., 40.)
                        .border(1., rgba(BORDER))
                        .center()
                        .radius(20.)
                        .fill(rgba(0x09090BC0))
                        .child(Icon::Play.render(22., TEXT)),
                )
        }
        if let Some(ms) = c.duration_ms {
            let duration = clip::ui_kit::theme::fmt_secs((ms / 1000) as u32);
            thumb = thumb.child(
                row()
                    .absolute(0., h - 25.)
                    .w(w)
                    .px(6.)
                    .child(el().grow(1.))
                    .child(
                        row()
                            .radius(3.)
                            .px(6.)
                            .py(2.)
                            .fill(rgba(0x09090BE0))
                            .child(label(duration).font(style(FS_CAP))),
                    ),
            );
        }
        let mut meta = String::with_capacity(40);
        meta.push_str(&fmt_size(c.size_bytes));
        if let Some(height) = c.height {
            write!(meta, " · {}p", if height == 1088 { 1080 } else { height }).unwrap()
        }
        if let Some(date) = short_date(&c.stem) {
            meta.push_str(" · ");
            meta.push_str(&date)
        }
        let menu = p.clone();
        let thumb = thumb
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut Self, tx: &mut Tx| {
                let Some(i) = s.clips.items.iter().position(|c| c.path == p) else {
                    return;
                };
                let m = tx.mods();
                if s.clips.selecting || m.ctrl || m.cmd || m.shift {
                    s.clips.select(i, m.shift)
                } else {
                    s.open_player(s.clips.items[i].clone())
                }
            });
        let body = col()
            .w(w)
            .gap(2.)
            .child(thumb)
            .child(
                widgets::card_label(&c.display_name)
                    .w(w - 16.)
                    .px(8.)
                    .pt(6.)
                    .truncate_fade(),
            )
            .child(
                label(meta)
                    .px(8.)
                    .color(C::srgb(if selected { TEXT } else { MUTED })),
            );
        let mut card = col()
            .key(k.clone())
            .w(outer_width)
            .padding(1.)
            .radius(RADIUS)
            .clip_rounded(RADIUS)
            .gap(5.)
            .fill(C::srgb(SURFACE))
            .border(
                1.,
                if selected {
                    C::srgb(ACCENT)
                } else {
                    rgba(BORDER)
                },
            )
            .on_visible(move |s: &mut Self, on, _| {
                if on {
                    s.clips.visible.insert(k.clone());
                } else {
                    s.clips.visible.remove(&k);
                }
                s.pump()
            })
            .on_secondary_press(move |s: &mut Self, pos, _| {
                if !s.clips.selected.contains(&menu) {
                    s.clips.version += 1;
                    s.clips.selected.clear();
                    s.clips.selected.insert(menu.clone());
                    s.clips.anchor = s.clips.items.iter().position(|c| c.path == menu);
                }
                s.clips.menu = Some((menu.clone(), pos.x, pos.y))
            })
            .child(body);
        if !g.selecting {
            let mut actions = row().w(w).px(8.).pb(8.).gap(4.).center_y().child(
                self.action_button(c, Icon::Share, self.share_spec(c).0, true)
                    .grow(1.),
            );
            for (icon, title) in [
                (Icon::Cut, "Trim"),
                (Icon::FolderOpen, "View in File Explorer"),
                (Icon::Edit, "Rename"),
                (Icon::Delete, "Delete"),
            ] {
                actions = actions.child(self.action_button(c, icon, title, false))
            }
            card = card.child(actions)
        }
        card
    }
    pub fn gallery(&self, width: f32) -> El {
        if self.clips.items.is_empty() {
            let hotkey = self
                .state
                .as_ref()
                .map(|s| s.hotkey_label.as_str())
                .filter(|v| !v.is_empty())
                .unwrap_or("F9");
            return col().grow(1.).w_full().center().child(
                self.measure_page(
                    col()
                        .key("empty-page")
                        .padding(PAGE_PAD)
                        .w_full()
                        .center()
                        .gap(GAP)
                        .child(rune::icon(GALLERY, 32.).color(C::srgb(MUTED)))
                        .child(label("No clips yet").font(style(FS_TITLE)))
                        .child(widgets::card_subtitle(format!(
                            "Press {hotkey} while in a game to save a clip"
                        )))
                        .child(button("Open clips folder", Secondary, Self::open_folder)),
                    0,
                ),
            );
        }
        let w = (width - PAGE_PAD * 2. - 16.) / 3.;
        let viewport = col()
            .key("clips")
            .h(0.)
            .grow(1.)
            .w_full()
            .scroll(ScrollSpec::default())
            .on_scroll_offset_state(|s: &mut ShellView, pos: ScrollPos, tx: &mut Tx| {
                if !s.media.is_open() {
                    s.clips.scroll_y = pos.offset[1];
                }
                tx.live_only();
            })
            .on_layout_tx(|s: &mut ShellView, _, tx: &mut Tx| {
                if s.clips.restore_scroll {
                    s.clips.restore_scroll = false;
                    tx.scroll_to_instant("clips", 0., s.clips.scroll_y);
                } else {
                    tx.live_only();
                }
            });
        let mut grid = col().key("grid-page").w_full().padding(PAGE_PAD).gap(8.);
        for chunk in self.clips.items.chunks(3) {
            let mut line = row().gap(8.);
            for c in chunk {
                line = line.child(self.card(c, w))
            }
            grid = grid.child(line)
        }
        viewport.child(self.measure_page(grid, self.clips.items.len().div_ceil(3)))
    }
    pub fn context_menu(&self, w: f32, h: f32) -> Option<El> {
        let (path, x, y) = self.clips.menu.as_ref()?;
        let c = self.clips.items.iter().find(|c| &c.path == path)?;
        let mut menu = col()
            .absolute(
                x.min(w - 184.).max(0.),
                y.min(
                    h - if self.clips.selected.len() > 1 {
                        72.
                    } else {
                        153.
                    },
                )
                .max(0.),
            )
            .w(184.)
            .border(1., rgba(BORDER))
            .padding(6.)
            .radius(6.)
            .fill(C::srgb(POPOVER));
        if self.clips.selected.len() > 1 {
            menu = menu
                .child(button(
                    &format!("Delete {} selected", self.clips.selected.len()),
                    DestructiveGhost,
                    Self::delete_selected,
                ))
                .child(button("Clear selection", Ghost, |s| s.clips.clear()))
        } else {
            for (icon, title) in [
                (Icon::Cut, "Trim clip"),
                (
                    Icon::Share,
                    match self.share_spec(c) {
                        (_, Some(ShareAction::ShareLink)) => "Share & copy link",
                        (title, _) => title,
                    },
                ),
                (Icon::FolderOpen, "View in File Explorer"),
                (Icon::Edit, "Rename"),
            ] {
                menu = menu.child(
                    self.action_button(c, icon, title, true)
                        .w_full()
                        .fill(C::TRANSPARENT)
                        .border(0., C::TRANSPARENT),
                )
            }
            menu = menu.child(el().w_full().h(1.).fill(rgba(BORDER))).child(
                button("Delete", DestructiveGhost, Self::delete_selected)
                    .h(28.)
                    .w_full(),
            );
        }
        Some(
            el().absolute(0., 0.)
                .w_full()
                .h_full()
                .on_press(|s: &mut Self| s.clips.menu = None)
                .child(menu),
        )
    }
}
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
