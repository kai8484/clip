//! Cloudflare R2 page: share credentials, invite import, storage usage, auto-delete, friend
//! invites and the "clear R2" actions.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    div, px, rgb, AnyElement, ClickEvent, Context, ElementId, EventEmitter, IntoElement, Render,
    SharedString, Subscription, Window,
};

use clip::app::runtime::SharedApp;
use clip::app::state::FrontendConfig;
use clip::share::{R2Friend, R2Stats};

use crate::modals::ConfirmSpec;
use crate::theme::{DANGER, FS_CAP, FS_SM, MUTED, TEXT};
use crate::widgets::{
    button, card, card_label, card_row, card_stack, flex_row_end, format_bytes, hint_text,
    inner_row, measured_page, meter, plural, segmented_control, select_dropdown, spawn_bg,
    ButtonSize, ButtonVariant, DropdownState, TextField, CARD_GAP, PAGE_PADDING,
};

const LABEL_WIDTH: f32 = 102.0;
const R2_FREE_TIER_FALLBACK: u64 = 10_000_000_000;
const TTL_CAPTION_OWNER: &str = "Applies only to your clips in R2: expired clips stop loading right away, and an hourly sweep deletes them.";
const TTL_CAPTION_FRIEND: &str =
    "Applies only to your clips in R2 — does not change the owner's or other friends' settings.";

const TTL_SECONDS: [u64; 6] = [86400, 259200, 604800, 1209600, 2592000, 0];
const TTL_OPTIONS: &[(&str, &str)] = &[
    ("86400", "24 h"),
    ("259200", "3 d"),
    ("604800", "7 d"),
    ("1209600", "14 d"),
    ("2592000", "30 d"),
    ("0", "Never"),
];
const QUOTA_PRESETS: [(u64, &str); 4] = [
    (0, "No limit"),
    (1_000_000_000, "1 GB"),
    (2_000_000_000, "2 GB"),
    (5_000_000_000, "5 GB"),
];

// ---- events -------------------------------------------------------------------------------

#[derive(Clone)]
pub enum R2Action {
    Revoke { id: String },
    Purge { scope: &'static str },
}

pub enum CloudflareEvent {
    Confirm { spec: ConfirmSpec, action: R2Action },
    ClipsChanged,
}

impl EventEmitter<CloudflareEvent> for CloudflareView {}

// ---- formatting ---------------------------------------------------------------------------

fn fmt_storage_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        let gb = bytes as f64 / 1e9;
        if (gb - gb.round()).abs() < f64::EPSILON {
            format!("{} GB", gb.round() as u64)
        } else {
            format!("{gb:.2} GB")
        }
    } else {
        format_bytes(bytes)
    }
}

fn fmt_ttl(seconds: u64) -> String {
    if seconds == 0 {
        "Never".into()
    } else if seconds.is_multiple_of(86400) {
        format!("{} d", seconds / 86400)
    } else if seconds.is_multiple_of(3600) {
        format!("{} h", seconds / 3600)
    } else {
        format!("{} min", (seconds / 60).max(1))
    }
}

struct StorageView {
    summary: String,
    detail: String,
    color: u32,
    fraction: f32,
}

fn label(text: &'static str) -> gpui::Div {
    card_label(text, LABEL_WIDTH)
}

// ---- view ---------------------------------------------------------------------------------

pub struct CloudflareView {
    core: SharedApp,
    cfg: FrontendConfig,
    stats: Option<R2Stats>,
    stats_error: Option<SharedString>,
    stats_loading: bool,
    stats_key: Option<(String, bool)>,
    seen_key: Option<(String, bool)>,
    invite_field: gpui::Entity<TextField>,
    share_url_field: gpui::Entity<TextField>,
    share_key_field: gpui::Entity<TextField>,
    friend_label_field: gpui::Entity<TextField>,
    quota: DropdownState,
    quota_index: usize,
    shown_url: String,
    placeholder_has_key: Option<bool>,
    import_busy: bool,
    invite_creating: bool,
    ttl_saving: bool,
    revoking: bool,
    purging: Option<&'static str>,
    disconnect_busy: bool,
    blur_registered: bool,
    blur_subscriptions: Vec<Subscription>,
    error: Option<SharedString>,
    content_height: Rc<Cell<f32>>,
}

impl CloudflareView {
    pub fn new(core: SharedApp, cfg: FrontendConfig, cx: &mut Context<Self>) -> Self {
        let share_url = cfg.share_url.clone();
        let has_key = cfg.has_share_key;
        let invite_field = cx.new(|cx| {
            TextField::new("Paste clip-cf:... invite code", cx).with_id("inp-r2-invite")
        });
        let share_url_field = cx.new(|cx| {
            let mut field =
                TextField::new("https://clips.yourdomain.com", cx).with_id("inp-share-url");
            field.set_value(&share_url);
            field
        });
        let share_key_field = cx.new(|cx| {
            let mut field = TextField::new(key_placeholder(has_key), cx).with_id("inp-share-key-input");
            field.set_masked(true);
            field.set_max_len(200);
            field
        });
        let friend_label_field =
            cx.new(|cx| TextField::new("Friend name", cx).with_id("inp-r2-friend-label"));
        Self {
            core,
            cfg,
            stats: None,
            stats_error: None,
            stats_loading: false,
            stats_key: None,
            seen_key: None,
            invite_field,
            share_url_field,
            share_key_field,
            friend_label_field,
            quota: DropdownState::default(),
            quota_index: 0,
            shown_url: share_url,
            placeholder_has_key: None,
            import_busy: false,
            invite_creating: false,
            ttl_saving: false,
            revoking: false,
            purging: None,
            disconnect_busy: false,
            blur_registered: false,
            blur_subscriptions: Vec::new(),
            error: None,
            content_height: Rc::new(Cell::new(0.0)),
        }
    }

    pub fn content_height(&self) -> f32 {
        let measured = self.content_height.get();
        if measured <= 0.0 {
            0.0
        } else {
            measured + 2.0 * PAGE_PADDING
        }
    }

    pub fn sync(&mut self, cfg: &FrontendConfig, window: &mut Window, cx: &mut Context<Self>) {
        let url_focused = self
            .share_url_field
            .read(cx)
            .focus_handle()
            .is_focused(window);
        if cfg.share_url != self.shown_url && !url_focused {
            self.shown_url = cfg.share_url.clone();
            self.share_url_field.update(cx, |field, cx| {
                field.set_value(&self.shown_url);
                cx.notify();
            });
        }
        if self.placeholder_has_key != Some(cfg.has_share_key) {
            self.placeholder_has_key = Some(cfg.has_share_key);
            let placeholder = key_placeholder(cfg.has_share_key);
            self.share_key_field
                .update(cx, |field, _| field.set_placeholder(placeholder));
        }
        self.cfg = cfg.clone();

        let key = self.share_identity();
        if self.seen_key.as_ref() != Some(&key) {
            self.seen_key = Some(key.clone());
            if !self.configured() {
                self.stats = None;
                self.stats_error = None;
                self.stats_key = None;
            } else if self.stats_key.as_ref() != Some(&key) {
                self.refresh_stats(cx);
            }
        }
    }

    fn share_identity(&self) -> (String, bool) {
        (self.cfg.share_url.trim().to_string(), self.cfg.has_share_key)
    }

    fn configured(&self) -> bool {
        !self.cfg.share_url.trim().is_empty() && self.cfg.has_share_key
    }

    fn connected_any(&self) -> bool {
        !self.cfg.share_url.trim().is_empty() || self.cfg.has_share_key
    }

    fn is_owner(&self) -> bool {
        self.stats.as_ref().is_some_and(|s| s.role == "owner")
    }

    fn is_friend(&self) -> bool {
        self.stats.as_ref().is_some_and(|s| s.role == "friend")
    }

    fn report_error(&mut self, err: String) {
        self.error = Some(SharedString::from(err));
    }

    fn connection_label(&self) -> String {
        if !self.configured() {
            return if self.connected_any() {
                "Not connected — set both Share URL and Upload key".into()
            } else {
                "Not connected".into()
            };
        }
        if self.is_friend() {
            let who = self
                .stats
                .as_ref()
                .and_then(|s| s.label.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or("invite");
            return format!("Connected as Friend ({who})");
        }
        if self.is_owner() {
            return "Connected as Owner".into();
        }
        "Connected".into()
    }

    fn storage_view(&self) -> StorageView {
        if !self.configured() {
            return StorageView {
                summary: "Not connected".into(),
                detail: "Connect Cloudflare R2 to see storage usage.".into(),
                color: MUTED,
                fraction: 0.0,
            };
        }
        if let Some(error) = &self.stats_error {
            return StorageView {
                summary: error.to_string(),
                detail: String::new(),
                color: DANGER,
                fraction: 0.0,
            };
        }
        let Some(stats) = &self.stats else {
            return StorageView {
                summary: "Loading…".into(),
                detail: "Reading bucket usage…".into(),
                color: MUTED,
                fraction: 0.0,
            };
        };

        let free = if stats.free_tier_bytes > 0 {
            stats.free_tier_bytes
        } else {
            R2_FREE_TIER_FALLBACK
        };
        let (used, bucket_used) = (stats.used_bytes, stats.bucket_used_bytes);
        let pct = |num: u64, den: u64| {
            if den > 0 {
                (num as f64 / den as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            }
        };

        if stats.role == "friend" {
            let detail = format!(
                "{} · {} (yours)",
                plural(stats.clip_count, "clip", "clips"),
                plural(stats.object_count, "object", "objects")
            );
            let (summary, fraction) = if stats.quota_bytes > 0 {
                (
                    format!(
                        "{} of {} limit used · {} left",
                        fmt_storage_size(used),
                        fmt_storage_size(stats.quota_bytes),
                        fmt_storage_size(stats.quota_bytes.saturating_sub(used))
                    ),
                    pct(used, stats.quota_bytes),
                )
            } else {
                (
                    format!(
                        "{} used by you · {} of {} bucket free tier left",
                        fmt_storage_size(used),
                        fmt_storage_size(free.saturating_sub(bucket_used)),
                        fmt_storage_size(free)
                    ),
                    pct(bucket_used, free),
                )
            };
            return StorageView {
                summary,
                detail,
                color: TEXT,
                fraction,
            };
        }

        let detail = format!(
            "You: {} ({}) · Bucket total: {} ({})",
            plural(stats.clip_count, "clip", "clips"),
            format_bytes(used),
            plural(stats.bucket_clip_count, "clip", "clips"),
            format_bytes(bucket_used)
        );
        let summary = if bucket_used > free {
            format!(
                "{} used · over {} free tier",
                fmt_storage_size(bucket_used),
                fmt_storage_size(free)
            )
        } else {
            format!(
                "{} used · {} of {} free tier left",
                fmt_storage_size(bucket_used),
                fmt_storage_size(free.saturating_sub(bucket_used)),
                fmt_storage_size(free)
            )
        };
        StorageView {
            summary,
            detail,
            color: TEXT,
            fraction: pct(bucket_used, free),
        }
    }

    // ---- runtime calls --------------------------------------------------------------------

    fn refresh_stats(&mut self, cx: &mut Context<Self>) {
        if !self.configured() || self.stats_loading {
            return;
        }
        self.stats_loading = true;
        self.stats_error = None;
        let key = self.share_identity();
        let core = self.core.clone();
        cx.notify();
        spawn_bg(
            cx,
            move || core.get_r2_stats(),
            move |this, result, cx| {
                this.stats_loading = false;
                this.stats_key = Some(key);
                match result {
                    Ok(stats) => {
                        this.stats = Some(stats);
                        this.stats_error = None;
                    }
                    Err(e) => {
                        this.stats = None;
                        this.stats_error = Some(SharedString::from(e));
                    }
                }
                cx.notify();
            },
        );
    }

    fn run_config_task(
        &mut self,
        cx: &mut Context<Self>,
        task: impl FnOnce(SharedApp) -> Result<FrontendConfig, String> + Send + 'static,
    ) {
        let core = self.core.clone();
        spawn_bg(cx, move || task(core), |this, result, cx| {
            match result {
                Ok(cfg) => {
                    this.shown_url = cfg.share_url.clone();
                    this.cfg = cfg;
                    this.error = None;
                }
                Err(e) => this.report_error(e),
            }
            cx.notify();
        });
    }

    fn clear_stats(&mut self) {
        self.stats = None;
        self.stats_key = None;
    }

    fn commit_share_url(&mut self, cx: &mut Context<Self>) {
        let url = self.share_url_field.read(cx).value().trim().to_string();
        if url == self.cfg.share_url.trim() {
            return;
        }
        self.shown_url = url.clone();
        self.cfg.share_url = url.clone();
        self.clear_stats();
        self.run_config_task(cx, move |core| {
            let mut cfg = { core.0.lock().unwrap().cfg.clone() };
            cfg.share_url = url;
            cfg.sanitize();
            core.set_config(cfg)
        });
    }

    fn commit_share_key(&mut self, cx: &mut Context<Self>) {
        let key = self.share_key_field.read(cx).value().trim().to_string();
        if key.is_empty() {
            return;
        }
        self.share_key_field.update(cx, |field, cx| {
            field.set_value("");
            cx.notify();
        });
        self.cfg.has_share_key = true;
        self.clear_stats();
        self.run_config_task(cx, move |core| core.set_share_key(key));
    }

    fn clear_share_key(&mut self, cx: &mut Context<Self>) {
        self.cfg.has_share_key = false;
        self.clear_stats();
        self.run_config_task(cx, move |core| core.set_share_key(String::new()));
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if !self.connected_any() || self.disconnect_busy {
            return;
        }
        self.disconnect_busy = true;
        self.shown_url.clear();
        self.share_url_field.update(cx, |field, cx| {
            field.set_value("");
            cx.notify();
        });
        self.clear_stats();
        cx.notify();
        let core = self.core.clone();
        spawn_bg(cx, move || core.disconnect_r2(), |this, result, cx| {
            this.disconnect_busy = false;
            match result {
                Ok(cfg) => {
                    this.cfg = cfg;
                    this.error = None;
                }
                Err(e) => this.report_error(e),
            }
            cx.notify();
        });
    }

    fn import_invite(&mut self, cx: &mut Context<Self>) {
        if self.import_busy {
            return;
        }
        let invite = self.invite_field.read(cx).value().trim().to_string();
        if invite.is_empty() {
            self.error = Some("Paste an invite code first".into());
            return;
        }
        self.import_busy = true;
        cx.notify();
        let core = self.core.clone();
        spawn_bg(cx, move || core.import_cf_invite(invite), |this, result, cx| {
            this.import_busy = false;
            match result {
                Ok(cfg) => {
                    this.shown_url = cfg.share_url.clone();
                    this.cfg = cfg;
                    this.invite_field.update(cx, |f, cx| {
                        f.set_value("");
                        cx.notify();
                    });
                    this.share_url_field.update(cx, |f, cx| {
                        f.set_value(&this.shown_url);
                        cx.notify();
                    });
                    this.clear_stats();
                    this.seen_key = None;
                    this.error = None;
                    this.refresh_stats(cx);
                    cx.emit(CloudflareEvent::ClipsChanged);
                }
                Err(e) => this.report_error(e),
            }
            cx.notify();
        });
    }

    fn set_ttl(&mut self, ttl: u64, cx: &mut Context<Self>) {
        if !self.configured()
            || self.ttl_saving
            || self.stats.as_ref().is_some_and(|s| s.ttl_seconds == ttl)
        {
            return;
        }
        self.ttl_saving = true;
        if let Some(stats) = self.stats.as_mut() {
            stats.ttl_seconds = ttl;
        }
        cx.notify();
        let core = self.core.clone();
        spawn_bg(cx, move || core.set_r2_ttl(ttl), |this, result, cx| {
            this.ttl_saving = false;
            match result {
                Ok(saved) => {
                    if let Some(stats) = this.stats.as_mut() {
                        stats.ttl_seconds = saved;
                    }
                }
                Err(e) => this.report_error(e),
            }
            cx.notify();
        });
    }

    fn create_invite(&mut self, cx: &mut Context<Self>) {
        if !self.is_owner() || self.invite_creating {
            return;
        }
        let label = self.friend_label_field.read(cx).value().trim().to_string();
        if label.is_empty() {
            self.error = Some("Enter a friend name first".into());
            return;
        }
        let quota_bytes = QUOTA_PRESETS.get(self.quota_index).map_or(0, |&(b, _)| b);
        self.invite_creating = true;
        self.quota.close();
        cx.notify();
        let core = self.core.clone();
        spawn_bg(
            cx,
            move || core.create_r2_invite(label, quota_bytes),
            |this, result, cx| {
                this.invite_creating = false;
                match result {
                    Ok(_) => {
                        this.friend_label_field.update(cx, |f, cx| {
                            f.set_value("");
                            cx.notify();
                        });
                        this.refresh_stats(cx);
                    }
                    Err(e) => this.report_error(e),
                }
                cx.notify();
            },
        );
    }

    pub fn run_action(&mut self, action: R2Action, checked: bool, cx: &mut Context<Self>) {
        let core = self.core.clone();
        match action {
            R2Action::Revoke { id } => {
                self.revoking = true;
                cx.notify();
                spawn_bg(
                    cx,
                    move || core.revoke_r2_invite(id, checked),
                    move |this, result, cx| {
                        this.revoking = false;
                        match result {
                            Ok(_) => {
                                if checked {
                                    cx.emit(CloudflareEvent::ClipsChanged);
                                }
                                this.refresh_stats(cx);
                            }
                            Err(e) => this.report_error(e),
                        }
                        cx.notify();
                    },
                );
            }
            R2Action::Purge { scope } => {
                self.purging = Some(scope);
                cx.notify();
                spawn_bg(
                    cx,
                    move || core.delete_all_r2_clips(Some(scope.to_string())),
                    |this, result, cx| {
                        this.purging = None;
                        match result {
                            Ok(_) => {
                                cx.emit(CloudflareEvent::ClipsChanged);
                                this.refresh_stats(cx);
                            }
                            Err(e) => this.report_error(e),
                        }
                        cx.notify();
                    },
                );
            }
        }
    }

    // ---- confirmations --------------------------------------------------------------------

    fn friend_meta(friend: &R2Friend) -> String {
        let used = if friend.quota_bytes > 0 {
            format!(
                "{} of {}",
                format_bytes(friend.used_bytes),
                fmt_storage_size(friend.quota_bytes)
            )
        } else {
            format_bytes(friend.used_bytes)
        };
        format!(
            "{} · {} · Auto-delete {}",
            plural(friend.clip_count, "clip", "clips"),
            used,
            fmt_ttl(friend.ttl_seconds)
        )
    }

    fn ask_revoke(&mut self, friend: &R2Friend, cx: &mut Context<Self>) {
        let name = if friend.label.trim().is_empty() {
            "this friend"
        } else {
            friend.label.as_str()
        };
        let spec = ConfirmSpec::new(format!("Revoke {name}?"), "Revoke")
            .subtitle(Self::friend_meta(friend))
            .body("This friend can no longer upload clips with the invite code.")
            .checkbox("Also delete this friend's clips from R2", false);
        cx.emit(CloudflareEvent::Confirm {
            spec,
            action: R2Action::Revoke {
                id: friend.id.clone(),
            },
        });
    }

    fn ask_purge(&mut self, scope: &'static str, cx: &mut Context<Self>) {
        if !self.configured() || self.purging.is_some() {
            return;
        }
        let Some(stats) = self.stats.clone() else {
            self.refresh_stats(cx);
            return;
        };
        let mine = scope == "mine";
        let owner = stats.role == "owner";
        let (clips, bytes) = if mine {
            (stats.clip_count, stats.used_bytes)
        } else {
            (stats.bucket_clip_count, stats.bucket_used_bytes)
        };
        let (title, confirm, prefix, body) = if mine {
            (
                "Delete my clips in R2?",
                "Delete mine",
                "You",
                format!(
                    "Your clips are deleted from R2 and their cached share links stop working.{}",
                    if owner {
                        " Your friends' clips stay untouched."
                    } else {
                        ""
                    }
                ),
            )
        } else {
            (
                "Delete everybody's clips in R2?",
                "Delete everybody's",
                "Bucket total",
                "Every clip in your Cloudflare R2 bucket is deleted — including clips your friends uploaded — and the cached share links stop working.".into(),
            )
        };
        let spec = ConfirmSpec::new(title, confirm)
            .subtitle(format!(
                "{prefix}: {} · {}",
                plural(clips, "clip", "clips"),
                format_bytes(bytes)
            ))
            .body(body)
            .body("The .mp4 files in your clips folder on this PC are not touched.");
        cx.emit(CloudflareEvent::Confirm {
            spec,
            action: R2Action::Purge { scope },
        });
    }

    // ---- cards ----------------------------------------------------------------------------

    fn invite_import_card(&self, cx: &mut Context<Self>) -> AnyElement {
        card_row(
            label("Friend invite"),
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w(px(0.0)).child(self.invite_field.clone()))
                .child(button(
                    "btn-r2-import",
                    if self.import_busy { "Connecting…" } else { "Connect" },
                    ButtonVariant::Primary,
                    ButtonSize::Xs,
                    self.import_busy,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.import_invite(cx)),
                )),
        )
    }

    fn credentials_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let url_card = card()
            .flex_col()
            .items_start()
            .gap(px(4.0))
            .child(hint_text("Share URL"))
            .child(self.share_url_field.clone());
        let key_card = card()
            .flex_col()
            .items_start()
            .gap(px(4.0))
            .child(hint_text("Upload key"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .child(div().flex_1().min_w(px(0.0)).child(self.share_key_field.clone()))
                    .child(button(
                        "btn-clear-share-key",
                        "Clear",
                        ButtonVariant::Secondary,
                        ButtonSize::Xs,
                        !self.cfg.has_share_key,
                        cx.listener(|this, _: &ClickEvent, _, cx| this.clear_share_key(cx)),
                    )),
            );
        div()
            .flex()
            .items_start()
            .gap(px(CARD_GAP))
            .child(div().flex_1().min_w(px(0.0)).child(url_card))
            .child(div().flex_1().min_w(px(0.0)).child(key_card))
            .into_any_element()
    }

    fn connection_card(&self, cx: &mut Context<Self>) -> AnyElement {
        card_row(
            label("Connection"),
            flex_row_end()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(FS_SM))
                        .text_color(rgb(if self.configured() { TEXT } else { MUTED }))
                        .child(self.connection_label()),
                )
                .child(button(
                    "btn-r2-disconnect",
                    if self.disconnect_busy {
                        "Disconnecting…"
                    } else {
                        "Disconnect"
                    },
                    ButtonVariant::Secondary,
                    ButtonSize::Xs,
                    !self.connected_any() || self.disconnect_busy,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.disconnect(cx)),
                )),
        )
    }

    fn storage_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = self.storage_view();
        card_stack()
            .child(
                inner_row().child(label("R2 storage")).child(
                    flex_row_end()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .text_size(px(FS_SM))
                                .text_color(rgb(view.color))
                                .child(view.summary),
                        )
                        .child(button(
                            "btn-r2-refresh",
                            if self.stats_loading { "Refreshing…" } else { "Refresh" },
                            ButtonVariant::Secondary,
                            ButtonSize::Xs,
                            !self.configured() || self.stats_loading,
                            cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_stats(cx)),
                        )),
                ),
            )
            .child(meter("r2-storage-meter", view.fraction))
            .child(div().text_size(px(FS_CAP)).text_color(rgb(MUTED)).child(view.detail))
            .into_any_element()
    }

    fn ttl_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.stats.as_ref().map(|s| s.ttl_seconds);
        let active = current
            .and_then(|ttl| TTL_SECONDS.iter().position(|&s| s == ttl))
            .unwrap_or(usize::MAX);
        let control = segmented_control(
            "seg-r2-ttl",
            TTL_OPTIONS,
            active,
            cx.processor(|this: &mut CloudflareView, index: usize, _, cx| {
                if let Some(&seconds) = TTL_SECONDS.get(index) {
                    this.set_ttl(seconds, cx);
                }
            }),
        );
        let base_caption = if self.is_friend() {
            TTL_CAPTION_FRIEND
        } else {
            TTL_CAPTION_OWNER
        };
        let hint = match current {
            Some(ttl) if !TTL_SECONDS.contains(&ttl) => {
                format!("Custom ({}) · {base_caption}", fmt_ttl(ttl))
            }
            _ => base_caption.to_string(),
        };
        card_stack()
            .child(inner_row().child(label("Auto-delete")).child(control))
            .child(div().text_size(px(FS_CAP)).text_color(rgb(MUTED)).child(hint))
            .into_any_element()
    }

    fn invites_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let quota_options: Vec<SharedString> = QUOTA_PRESETS
            .iter()
            .map(|&(_, label)| SharedString::from(label))
            .collect();
        let form = inner_row().child(label("Friend invites")).child(
            flex_row_end()
                .child(div().flex_1().min_w(px(0.0)).child(self.friend_label_field.clone()))
                .child(div().w(px(110.0)).flex_shrink_0().child(select_dropdown(
                    "sel-r2-friend-quota",
                    &self.quota,
                    quota_options,
                    self.quota_index,
                    false,
                    cx.processor(|this: &mut CloudflareView, index: usize, _, cx| {
                        this.quota_index = index;
                        this.quota.close();
                        cx.notify();
                    }),
                )))
                .child(button(
                    "btn-r2-create-invite",
                    if self.invite_creating {
                        "Creating…"
                    } else {
                        "Create & copy invite"
                    },
                    ButtonVariant::Primary,
                    ButtonSize::Xs,
                    !self.configured() || self.invite_creating,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.create_invite(cx)),
                )),
        );

        let friends = self
            .stats
            .as_ref()
            .filter(|s| s.role == "owner")
            .map(|s| s.friends.as_slice())
            .unwrap_or(&[]);

        let list: AnyElement = if friends.is_empty() {
            div()
                .text_size(px(FS_SM))
                .text_color(rgb(MUTED))
                .child("No friend invites yet.")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(friends.iter().enumerate().map(|(i, friend)| {
                    let name: SharedString = if friend.label.trim().is_empty() {
                        "Friend".into()
                    } else {
                        friend.label.clone().into()
                    };
                    let friend_id = friend.id.clone();
                    inner_row()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.0))
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(FS_SM))
                                        .text_color(rgb(TEXT))
                                        .truncate()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_size(px(FS_CAP))
                                        .text_color(rgb(MUTED))
                                        .truncate()
                                        .child(Self::friend_meta(friend)),
                                ),
                        )
                        .child(button(
                            ElementId::Name(SharedString::from(format!("btn-r2-revoke-{i}"))),
                            "Revoke",
                            ButtonVariant::Secondary,
                            ButtonSize::Xs,
                            self.revoking,
                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if let Some(found) = this
                                    .stats
                                    .as_ref()
                                    .and_then(|s| s.friends.iter().find(|f| f.id == friend_id))
                                    .cloned()
                                {
                                    this.ask_revoke(&found, cx);
                                }
                            }),
                        ))
                }))
                .into_any_element()
        };

        card_stack().child(form).child(list).into_any_element()
    }

    fn clear_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let owner = self.is_owner();
        let disabled = !self.configured() || self.purging.is_some();
        let mut control = flex_row_end()
            .child(hint_text("Local .mp4 files on this PC stay safe."))
            .child(button(
                "btn-r2-delete-mine",
                if self.purging == Some("mine") {
                    "Deleting…"
                } else if owner {
                    "Delete my clips"
                } else {
                    "Delete my clips in R2"
                },
                if owner {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::DangerSolid
                },
                ButtonSize::Xs,
                disabled,
                cx.listener(|this, _: &ClickEvent, _, cx| this.ask_purge("mine", cx)),
            ));
        if owner {
            control = control.child(button(
                "btn-r2-delete-all",
                if self.purging == Some("all") {
                    "Deleting…"
                } else {
                    "Delete everybody's clips"
                },
                ButtonVariant::DangerSolid,
                ButtonSize::Xs,
                disabled,
                cx.listener(|this, _: &ClickEvent, _, cx| this.ask_purge("all", cx)),
            ));
        }
        card_row(label("Clear R2"), control)
    }
}

fn key_placeholder(has_key: bool) -> &'static str {
    if has_key {
        "Configured (enter a new key to replace)"
    } else {
        "Secret upload key"
    }
}

impl Render for CloudflareView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.blur_registered {
            self.blur_registered = true;
            let handle = self.share_url_field.read(cx).focus_handle().clone();
            let sub = cx.on_blur(&handle, window, |this, _, cx| this.commit_share_url(cx));
            self.blur_subscriptions = vec![sub];
        }

        let mut cards: Vec<AnyElement> = Vec::with_capacity(7);
        if !self.configured() {
            cards.push(self.invite_import_card(cx));
        }
        cards.push(self.credentials_card(cx));
        cards.push(self.connection_card(cx));
        cards.push(self.storage_card(cx));
        cards.push(self.ttl_card(cx));
        if self.configured() && self.is_owner() {
            cards.push(self.invites_card(cx));
        }
        cards.push(self.clear_card(cx));

        measured_page(
            "cloudflare-page",
            self.error.clone(),
            self.content_height.clone(),
            div().flex().flex_col().gap(px(CARD_GAP)).children(cards),
        )
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
            let focused = |f: &gpui::Entity<TextField>| f.read(cx).focus_handle().is_focused(window);
            match event.keystroke.key.as_str() {
                "enter" if focused(&this.share_url_field) => this.commit_share_url(cx),
                "enter" if focused(&this.share_key_field) => this.commit_share_key(cx),
                "enter" if focused(&this.invite_field) => this.import_invite(cx),
                "enter" if focused(&this.friend_label_field) => this.create_invite(cx),
                "escape" if focused(&this.share_url_field) => this.commit_share_url(cx),
                _ => return,
            }
            cx.stop_propagation();
        }))
    }
}
