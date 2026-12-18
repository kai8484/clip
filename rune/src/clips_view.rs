use crate::{
    icons::Icon,
    modals::ConfirmAction,
    share::{self, ShareAction},
    shell::{button, label, ShellView},
    theme::*,
    widgets::{self, Button::*},
};
use clip::app::clips::{ClipEntry, ClipUploadStateEvent};
use rune::{col, el, row, Color as C, El, Pixels, ScrollSpec, Tx};
use std::collections::{HashMap, HashSet, VecDeque};

enum Preview {
    Loading,
    Ready(Pixels),
    Failed,
}
#[derive(Default)]
pub struct ClipsView {
    pub items: Vec<ClipEntry>,
    pub selected: HashSet<String>,
    pub selecting: bool,
    pub menu: Option<(String, f32, f32)>,
    anchor: Option<usize>,
    hover: Option<String>,
    previews: HashMap<String, Preview>,
    order: VecDeque<String>,
    visible: HashSet<String>,
    workers: usize,
    copied: Option<(String, std::time::Instant)>,
}
fn key(c: &ClipEntry) -> String {
    format!("{}:{}:{}", c.path, c.modified_ms, c.size_bytes)
}
impl ClipsView {
    pub fn replace(&mut self, mut items: Vec<ClipEntry>) {
        let paths: HashSet<_> = items.iter().map(|c| c.path.clone()).collect();
        self.selected.retain(|p| paths.contains(p));
        self.anchor = None;
        self.menu = None;
        let keys: HashSet<_> = items.iter().map(key).collect();
        self.visible.retain(|k| keys.contains(k));
        self.order.retain(|k| keys.contains(k));
        self.previews.retain(|k, _| keys.contains(k));
        let old: HashMap<_, _> = self.items.iter().map(|c| (key(c), c)).collect();
        for c in &mut items {
            if let Some(prev) = old.get(&key(c)) {
                c.height = c.height.or(prev.height);
                c.duration_ms = c.duration_ms.or(prev.duration_ms)
            }
        }
        self.items = items;
    }
    pub fn upload(&mut self, event: ClipUploadStateEvent) {
        if let Some(c) = self.items.iter_mut().find(|c| c.path == event.path) {
            c.uploading = event.uploading;
            c.uploaded_url = event.uploaded_url
        }
    }
    pub fn clear(&mut self) {
        self.selected.clear();
        self.selecting = false;
        self.anchor = None;
        self.menu = None
    }
    pub fn select_all(&mut self) {
        self.selecting = true;
        self.selected = self.items.iter().map(|c| c.path.clone()).collect()
    }
    pub fn toggle_all(&mut self) {
        if self.selected.len() == self.items.len() {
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
            let Some(c) = g.items.iter().find(|c| key(c) == k) else {
                g.visible.remove(&k);
                continue;
            };
            let path = c.path.clone();
            if g.previews.len() >= 64 {
                let Some(i) = g.order.iter().position(|p| !g.visible.contains(p)) else {
                    break;
                };
                if let Some(p) = g.order.remove(i) {
                    g.previews.remove(&p);
                }
            }
            g.workers += 1;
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
            self.confirm(ConfirmAction::Delete(
                self.clips.selected.iter().cloned().collect(),
            ))
        }
    }
    pub(crate) fn share_spec(&self, c: &ClipEntry) -> (&'static str, ShareAction, bool) {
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
        let action = self.share_spec(&c).1;
        let path = c.path.clone();
        if action == ShareAction::Busy {
            return;
        }
        self.background(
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
                ShareAction::Busy => Ok(()),
            },
            move |s, result| {
                if let Err(e) = result {
                    s.error = Some(e)
                } else if action != ShareAction::CopyFile {
                    let token = (path, std::time::Instant::now());
                    s.clips.copied = Some(token.clone());
                    s.background(
                        |_| std::thread::sleep(share::COPIED_FEEDBACK),
                        move |s, _| {
                            if s.clips.copied.as_ref() == Some(&token) {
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
            self.player = None;
        }
        match icon {
            Icon::Cut => self.open_trim(c),
            Icon::Edit => self.rename(c, tx),
            Icon::Delete => self.confirm(ConfirmAction::Delete(vec![c.path])),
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
            .h(28.)
            .radius(4.)
            .hover_fill(C::srgb(CONTROL_HOVER))
            .gap(6.);
        b = if wide {
            b.px(8.).child(label(title))
        } else {
            b.w(28.)
                .child(icon.render(15., if icon == Icon::Delete { DANGER } else { TEXT }))
        };
        if icon != Icon::Share || !c.uploading {
            b = b.on_press(move |s: &mut Self, tx: &mut Tx| s.action(&path, icon, tx))
        }
        widgets::tooltip(b, title)
    }
    fn card(&self, c: &ClipEntry, w: f32) -> El {
        let g = &self.clips;
        let h = w * 9. / 16.;
        let k = key(c);
        let p = c.path.clone();
        let hovered = g.hover.as_ref() == Some(&p);
        let selected = g.selected.contains(&p);
        let mut thumb = el().size(w, h).center().fill(C::srgb(SURFACE_DEEP));
        thumb = match g.previews.get(&k) {
            Some(Preview::Ready(img)) => thumb.pixels(img),
            Some(Preview::Failed) => {
                thumb.child(label("Preview unavailable").color(C::srgb(MUTED)))
            }
            _ => thumb.child(label("Loading…").color(C::srgb(MUTED))),
        };
        if hovered && !g.selecting {
            thumb = thumb.child(
                el().absolute(w / 2. - 21., h / 2. - 21.)
                    .size(42., 42.)
                    .center()
                    .radius(21.)
                    .fill(C::srgb(BG).alpha(0.8))
                    .child(Icon::Play.render(22., TEXT)),
            )
        }
        if let Some(ms) = c.duration_ms {
            let sec = ms / 1000;
            thumb = thumb.child(
                widgets::badge(&format!("{}:{:02}", sec / 60, sec % 60), TEXT)
                    .absolute(6., h - 26.),
            )
        }
        if g.selecting {
            thumb =
                thumb.child(widgets::badge(if selected { "✓" } else { "○" }, TEXT).absolute(6., 6.))
        }
        let mut meta = format!("{:.1} MB", c.size_bytes as f64 / 1048576.);
        if let Some(height) = c.height {
            meta.push_str(&format!(
                " · {}p",
                if height == 1088 { 1080 } else { height }
            ))
        }
        if let Some(date) = short_date(&c.stem) {
            meta.push_str(&format!(" · {date}"))
        }
        let hover = p.clone();
        let menu = p.clone();
        let body = col()
            .w(w)
            .gap(4.)
            .child(thumb)
            .child(
                label(&c.display_name)
                    .w(w - 12.)
                    .px(6.)
                    .truncate_fade()
                    .font(style(FS_MD)),
            )
            .child(
                label(meta)
                    .px(6.)
                    .color(C::srgb(if selected { TEXT } else { MUTED })),
            )
            .on_hover_change(move |s: &mut Self, on, _| {
                if on {
                    s.clips.hover = Some(hover.clone())
                } else if s.clips.hover.as_ref() == Some(&hover) {
                    s.clips.hover = None
                }
            })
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
        let mut card = col()
            .key(k.clone())
            .w(w)
            .radius(5.)
            .gap(5.)
            .fill(C::srgb(if selected { 0x38445A } else { SURFACE }))
            .on_visible(move |s: &mut Self, on, _| {
                if on {
                    s.clips.visible.insert(k.clone());
                } else {
                    s.clips.visible.remove(&k);
                }
                s.pump()
            })
            .on_secondary_press(move |s: &mut Self, pos, _| {
                s.clips.menu = Some((menu.clone(), pos.x, pos.y))
            })
            .child(body);
        if !g.selecting {
            let mut actions = row()
                .w(w)
                .px(5.)
                .center_y()
                .child(self.action_button(c, Icon::Share, self.share_spec(c).0, true))
                .child(el().grow(1.));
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
            return col()
                .grow(1.)
                .w_full()
                .center()
                .gap(GAP)
                .child(label("No clips yet").font(style(FS_TITLE)))
                .child(Self::folder());
        }
        let w = (width - INSET * 2. - 16.) / 3.;
        let mut grid = col()
            .key("clips")
            .h(0.)
            .grow(1.)
            .w_full()
            .padding(INSET)
            .gap(8.)
            .scroll(ScrollSpec::default());
        for chunk in self.clips.items.chunks(3) {
            let mut line = row().gap(8.);
            for c in chunk {
                line = line.child(self.card(c, w))
            }
            grid = grid.child(line)
        }
        grid
    }
    pub fn context_menu(&self, w: f32, h: f32) -> Option<El> {
        let (path, x, y) = self.clips.menu.as_ref()?;
        let c = self.clips.items.iter().find(|c| &c.path == path)?;
        let mut menu = col()
            .absolute(x.min(w - 200.).max(0.), y.min(h - 140.).max(0.))
            .w(194.)
            .padding(6.)
            .radius(6.)
            .fill(C::srgb(POPOVER));
        if self.clips.selected.len() > 1 {
            menu = menu
                .child(button("Delete selected", Danger, Self::delete_selected))
                .child(button("Clear selection", Ghost, |s| s.clips.clear()))
        } else {
            for (icon, title) in [
                (Icon::Cut, "Trim"),
                (Icon::Share, self.share_spec(c).0),
                (Icon::FolderOpen, "View in File Explorer"),
                (Icon::Edit, "Rename"),
            ] {
                menu = menu.child(self.action_button(c, icon, title, true))
            }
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
