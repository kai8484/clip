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
use clip::share::{PurgeScope, R2Friend, R2Stats, RevokeClips, Role};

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
/// Auto-delete choices, label first; `0` keeps clips forever.
const TTLS: [(&str, u64); 6] = [
    ("24 h", 86_400),
    ("3 d", 259_200),
    ("7 d", 604_800),
    ("14 d", 1_209_600),
    ("30 d", 2_592_000),
    ("Never", 0),
];
const QUOTA_OPTIONS: [(u64, &str); 4] = [
    (0, "No limit"),
    (1_000_000_000, "1 GB"),
    (2_000_000_000, "2 GB"),
    (5_000_000_000, "5 GB"),
];

// ---- events ---------------------------------------------------------------------------------

#[derive(Clone)]
pub enum R2Action {
    Revoke { id: String },
    Purge(PurgeScope),
}

pub enum CloudflareEvent {
    Confirm { spec: ConfirmSpec, action: R2Action },
    ClipsChanged,
}

impl EventEmitter<CloudflareEvent> for CloudflareView {}

// ---- state ----------------------------------------------------------------------------------

/// Latest `/admin/stats` read for the current share identity.
enum Stats {
    Idle,
    Loading,
    Ready(R2Stats),
    Failed(SharedString),
}

impl Stats {
    fn ready(&self) -> Option<&R2Stats> {
        match self {
            Self::Ready(stats) => Some(stats),
            _ => None,
        }
    }
}

/// The one long-running user action: it disables its controls and swaps its button label.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    None,
    Import,
    Invite,
    Ttl,
    Revoke,
    Purge(PurgeScope),
    Disconnect,
}

impl Busy {
    /// Verb shown on the button of the action that is running, if it has one.
    fn running(self) -> Option<&'static str> {
        match self {
            Self::Import => Some("Connecting…"),
            Self::Invite => Some("Creating…"),
            Self::Disconnect => Some("Disconnecting…"),
            Self::Purge(_) => Some("Deleting…"),
            Self::None | Self::Ttl | Self::Revoke => None,
        }
    }
}

// ---- formatting -----------------------------------------------------------------------------

/// Storage sizes at or above 1 GB in GB, smaller ones through [`format_bytes`].
fn fmt_size(bytes: u64) -> String {
    if bytes < 1_000_000_000 {
        return format_bytes(bytes);
    }
    let gb = bytes as f64 / 1e9;
    if (gb - gb.round()).abs() < f64::EPSILON {
        format!("{} GB", gb.round() as u64)
    } else {
        format!("{gb:.2} GB")
    }
}

fn fmt_ttl(seconds: u64) -> String {
    if seconds == 0 {
        "Never".into()
    } else if seconds.is_multiple_of(86_400) {
        format!("{} d", seconds / 86_400)
    } else if seconds.is_multiple_of(3600) {
        format!("{} h", seconds / 3600)
    } else {
        format!("{} min", (seconds / 60).max(1))
    }
}

/// Meter fraction for `num` out of `den`.
fn pct(num: u64, den: u64) -> f32 {
    if den == 0 {
        0.0
    } else {
        (num as f64 / den as f64).clamp(0.0, 1.0) as f32
    }
}

/// One storage row: summary line, caption and meter fill.
struct StorageView {
    summary: String,
    detail: String,
    color: u32,
    fraction: f32,
}

impl StorageView {
    /// A status line without a meter (not connected, loading or failed).
    fn message(summary: impl Into<String>, detail: &str, color: u32) -> Self {
        Self {
            summary: summary.into(),
            detail: detail.to_string(),
            color,
            fraction: 0.0,
        }
    }
}

/// Summary, caption and meter fill for a loaded `/admin/stats`.
fn storage_view(stats: &R2Stats) -> StorageView {
    let free = if stats.free_tier_bytes > 0 { stats.free_tier_bytes } else { R2_FREE_TIER_FALLBACK };
    let (used, bucket, quota) = (stats.used_bytes, stats.bucket_used_bytes, stats.quota_bytes);
    if stats.role == Role::Friend {
        let (summary, fraction) = if quota > 0 {
            (format!("{} of {} limit used · {} left", fmt_size(used), fmt_size(quota), fmt_size(quota.saturating_sub(used))), pct(used, quota))
        } else {
            (format!("{} used by you · {} of {} bucket free tier left", fmt_size(used), fmt_size(free.saturating_sub(bucket)), fmt_size(free)), pct(bucket, free))
        };
        let detail = format!("{} · {} (yours)", plural(stats.clip_count, "clip", "clips"), plural(stats.object_count, "object", "objects"));
        return StorageView { summary, detail, color: TEXT, fraction };
    }
    let summary = if bucket > free {
        format!("{} used · over {} free tier", fmt_size(bucket), fmt_size(free))
    } else {
        format!("{} used · {} of {} free tier left", fmt_size(bucket), fmt_size(free.saturating_sub(bucket)), fmt_size(free))
    };
    let detail = format!(
        "You: {} ({}) · Bucket total: {} ({})",
        plural(stats.clip_count, "clip", "clips"),
        format_bytes(used),
        plural(stats.bucket_clip_count, "clip", "clips"),
        format_bytes(bucket)
    );
    StorageView { summary, detail, color: TEXT, fraction: pct(bucket, free) }
}

/// Usage and auto-delete summary for one friend invite.
fn friend_meta(friend: &R2Friend) -> String {
    let used = if friend.quota_bytes > 0 {
        format!("{} of {}", format_bytes(friend.used_bytes), fmt_size(friend.quota_bytes))
    } else {
        format_bytes(friend.used_bytes)
    };
    format!("{} · {used} · Auto-delete {}", plural(friend.clip_count, "clip", "clips"), fmt_ttl(friend.ttl_seconds))
}

fn key_placeholder(has_key: bool) -> &'static str {
    if has_key {
        "Configured (enter a new key to replace)"
    } else {
        "Secret upload key"
    }
}

/// Label on the left of a row, at the shared label width.
fn label(text: &'static str) -> gpui::Div {
    card_label(text, LABEL_WIDTH)
}

/// Single-line text that shrinks and ellipsizes inside a row.
fn text_line(text: impl IntoElement, size: f32, color: u32) -> gpui::Div {
    div().flex_1().min_w(px(0.0)).truncate().text_size(px(size)).text_color(rgb(color)).child(text)
}

/// Asks for confirmation before revoking `friend`, optionally deleting their clips.
fn ask_revoke(friend: &R2Friend, cx: &mut Context<CloudflareView>) {
    let name = if friend.label.trim().is_empty() { "this friend" } else { friend.label.as_str() };
    let spec = ConfirmSpec::new(format!("Revoke {name}?"), "Revoke")
        .subtitle(friend_meta(friend))
        .body("This friend can no longer upload clips with the invite code.")
        .checkbox("Also delete this friend's clips from R2", false);
    let action = R2Action::Revoke { id: friend.id.clone() };
    cx.emit(CloudflareEvent::Confirm { spec, action });
}

// ---- view -----------------------------------------------------------------------------------

pub struct CloudflareView {
    core: SharedApp,
    cfg: FrontendConfig,
    stats: Stats,
    /// Share identity the current `stats` (or the load in flight) belong to.
    stats_key: Option<(String, bool)>,
    busy: Busy,
    error: Option<SharedString>,
    invite_field: gpui::Entity<TextField>,
    url_field: gpui::Entity<TextField>,
    key_field: gpui::Entity<TextField>,
    friend_field: gpui::Entity<TextField>,
    quota: DropdownState,
    quota_index: usize,
    shown_url: String,
    placeholder_has_key: Option<bool>,
    blur: Option<Subscription>,
    content_height: Rc<Cell<f32>>,
}

impl CloudflareView {
    pub fn new(core: SharedApp, cfg: FrontendConfig, cx: &mut Context<Self>) -> Self {
        let (shown_url, has_key) = (cfg.share_url.clone(), cfg.has_share_key());
        let invite_field = cx.new(|cx| TextField::new("Paste clip-cf:... invite code", cx).with_id("inp-r2-invite"));
        let url_field = cx.new(|cx| {
            let mut field = TextField::new("https://clips.yourdomain.com", cx).with_id("inp-share-url");
            field.set_value(&shown_url);
            field
        });
        let key_field = cx.new(|cx| {
            let mut field = TextField::new(key_placeholder(has_key), cx).with_id("inp-share-key-input");
            field.set_masked(true);
            field.set_max_len(200);
            field
        });
        let friend_field = cx.new(|cx| TextField::new("Friend name", cx).with_id("inp-r2-friend-label"));
        Self {
            core,
            cfg,
            stats: Stats::Idle,
            stats_key: None,
            busy: Busy::None,
            error: None,
            invite_field,
            url_field,
            key_field,
            friend_field,
            quota: DropdownState::default(),
            quota_index: 0,
            shown_url,
            placeholder_has_key: None,
            blur: None,
            content_height: Rc::new(Cell::new(0.0)),
        }
    }

    pub fn content_height(&self) -> f32 {
        let measured = self.content_height.get();
        if measured > 0.0 { measured + 2.0 * PAGE_PADDING } else { 0.0 }
    }

    /// Keeps the fields in step with the saved config and reloads stats when the target changes.
    pub fn sync(&mut self, cfg: &FrontendConfig, window: &mut Window, cx: &mut Context<Self>) {
        self.cfg = cfg.clone();
        let url_focused = self.url_field.read(cx).focus_handle().is_focused(window);
        if cfg.share_url != self.shown_url && !url_focused {
            self.shown_url.clone_from(&cfg.share_url);
            let shown = self.shown_url.clone();
            self.url_field.update(cx, |field, cx| { field.set_value(&shown); cx.notify(); });
        }
        if self.placeholder_has_key != Some(cfg.has_share_key()) {
            self.placeholder_has_key = Some(cfg.has_share_key());
            let placeholder = key_placeholder(cfg.has_share_key());
            self.key_field.update(cx, |field, _| field.set_placeholder(placeholder));
        }
        let key = self.identity();
        if self.stats_key.as_ref() != Some(&key) {
            self.stats_key = Some(key);
            self.stats = Stats::Idle;
            self.refresh_stats(cx);
        }
    }

    fn identity(&self) -> (String, bool) {
        (self.cfg.share_url.trim().to_string(), self.cfg.has_share_key())
    }

    fn configured(&self) -> bool {
        !self.cfg.share_url.trim().is_empty() && self.cfg.has_share_key()
    }

    fn connected_any(&self) -> bool {
        !self.cfg.share_url.trim().is_empty() || self.cfg.has_share_key()
    }

    fn is_owner(&self) -> bool {
        self.stats.ready().is_some_and(|stats| stats.role == Role::Owner)
    }

    fn is_friend(&self) -> bool {
        self.stats.ready().is_some_and(|stats| stats.role == Role::Friend)
    }

    /// True when no background action is running, so a new one can start.
    fn idle(&self) -> bool {
        self.busy == Busy::None
    }

    /// An extra-small action button; `style` is its variant and whether the context allows it.
    fn action_button(
        &self,
        id: &'static str,
        label: &'static str,
        busy: Busy,
        style: (ButtonVariant, bool),
        cx: &mut Context<Self>,
        run: fn(&mut Self, &mut Context<Self>),
    ) -> AnyElement {
        let (variant, enabled) = style;
        let text = if self.busy == busy { busy.running().unwrap_or(label) } else { label };
        let disabled = !enabled || !self.idle();
        button(id, text, variant, ButtonSize::Xs, disabled, cx.listener(move |this, _: &ClickEvent, _, cx| run(this, cx)))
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
        match self.stats.ready() {
            Some(stats) if stats.role == Role::Friend => {
                let who = stats.label.as_deref().filter(|name| !name.is_empty()).unwrap_or("invite");
                format!("Connected as Friend ({who})")
            }
            Some(_) => "Connected as Owner".into(),
            None => "Connected".into(),
        }
    }

    fn storage(&self) -> StorageView {
        match &self.stats {
            Stats::Idle => StorageView::message("Not connected", "Connect Cloudflare R2 to see storage usage.", MUTED),
            Stats::Loading => StorageView::message("Loading…", "Reading bucket usage…", MUTED),
            Stats::Failed(error) => StorageView::message(error.to_string(), "", DANGER),
            Stats::Ready(stats) => storage_view(stats),
        }
    }

    // ---- runtime calls ----------------------------------------------------------------------

    fn refresh_stats(&mut self, cx: &mut Context<Self>) {
        if !self.configured() || matches!(self.stats, Stats::Loading) {
            return;
        }
        self.stats = Stats::Loading;
        let key = self.identity();
        self.stats_key = Some(key.clone());
        let core = self.core.clone();
        cx.notify();
        spawn_bg(cx, move || core.get_r2_stats(), move |this, result, cx| {
            // A reply for a share target we have moved on from must not overwrite the current one.
            if this.stats_key.as_ref() == Some(&key) {
                this.stats = match result {
                    Ok(stats) => Stats::Ready(stats),
                    Err(error) => Stats::Failed(SharedString::from(error)),
                };
            }
            cx.notify();
        });
    }

    /// Runs `work` off the UI thread while `busy` is held, then applies `done` on the UI thread.
    fn run_busy<T: Send + 'static>(
        &mut self,
        busy: Busy,
        cx: &mut Context<Self>,
        work: impl FnOnce(SharedApp) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        self.busy = busy;
        cx.notify();
        let core = self.core.clone();
        spawn_bg(cx, move || work(core), move |this, result, cx| {
            this.busy = Busy::None;
            match result {
                Ok(value) => done(this, value, cx),
                Err(error) => this.report_error(error),
            }
            cx.notify();
        });
    }

    fn apply_config(&mut self, cfg: FrontendConfig) {
        self.shown_url.clone_from(&cfg.share_url);
        self.cfg = cfg;
        self.error = None;
    }

    /// Drops the cached stats after a config change so the next `sync` reloads them.
    fn reset_stats(&mut self) {
        self.stats = Stats::Idle;
        self.stats_key = None;
    }

    fn commit_share_url(&mut self, cx: &mut Context<Self>) {
        let url = self.url_field.read(cx).value().trim().to_string();
        if url == self.cfg.share_url.trim() {
            return;
        }
        self.shown_url.clone_from(&url);
        self.cfg.share_url.clone_from(&url);
        self.reset_stats();
        self.run_busy(Busy::None, cx, move |core| core.set_share_url(&url), |this, cfg, _| this.apply_config(cfg));
    }

    fn commit_share_key(&mut self, cx: &mut Context<Self>) {
        let key = self.key_field.read(cx).value().trim().to_string();
        if key.is_empty() {
            return;
        }
        self.key_field.update(cx, |field, cx| { field.set_value(""); cx.notify(); });
        self.cfg.set_has_share_key(true);
        self.reset_stats();
        self.run_busy(Busy::None, cx, move |core| core.set_share_key(&key), |this, cfg, _| this.apply_config(cfg));
    }

    fn clear_share_key(&mut self, cx: &mut Context<Self>) {
        self.cfg.set_has_share_key(false);
        self.reset_stats();
        let work = |core: SharedApp| core.set_share_key("");
        self.run_busy(Busy::None, cx, work, |this, cfg, _| this.apply_config(cfg));
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if !self.connected_any() || !self.idle() {
            return;
        }
        self.shown_url.clear();
        self.url_field.update(cx, |field, cx| { field.set_value(""); cx.notify(); });
        self.reset_stats();
        self.run_busy(Busy::Disconnect, cx, |core| core.disconnect_r2(), |this, cfg, _| this.apply_config(cfg));
    }

    fn import_invite(&mut self, cx: &mut Context<Self>) {
        if !self.idle() {
            return;
        }
        let invite = self.invite_field.read(cx).value().trim().to_string();
        if invite.is_empty() {
            self.error = Some("Paste an invite code first".into());
            return;
        }
        self.run_busy(Busy::Import, cx, move |core| core.import_cf_invite(&invite), |this, cfg, cx| {
            this.apply_config(cfg);
            this.invite_field.update(cx, |field, cx| { field.set_value(""); cx.notify(); });
            let shown = this.shown_url.clone();
            this.url_field.update(cx, |field, cx| { field.set_value(&shown); cx.notify(); });
            this.reset_stats();
            this.refresh_stats(cx);
            cx.emit(CloudflareEvent::ClipsChanged);
        });
    }

    fn set_ttl(&mut self, ttl: u64, cx: &mut Context<Self>) {
        let unchanged = self.stats.ready().is_some_and(|stats| stats.ttl_seconds == ttl);
        if !self.configured() || !self.idle() || unchanged {
            return;
        }
        // Show the choice immediately; the Worker's stored value replaces it on success.
        self.update_ttl(ttl);
        self.run_busy(Busy::Ttl, cx, move |core| core.set_r2_ttl(ttl), |this, saved, _| this.update_ttl(saved));
    }

    fn update_ttl(&mut self, ttl: u64) {
        if let Stats::Ready(stats) = &mut self.stats {
            stats.ttl_seconds = ttl;
        }
    }

    fn create_invite(&mut self, cx: &mut Context<Self>) {
        if !self.is_owner() || !self.idle() {
            return;
        }
        let label = self.friend_field.read(cx).value().trim().to_string();
        if label.is_empty() {
            self.error = Some("Enter a friend name first".into());
            return;
        }
        let quota = QUOTA_OPTIONS.get(self.quota_index).map_or(0, |&(bytes, _)| bytes);
        self.quota.close();
        self.run_busy(Busy::Invite, cx, move |core| core.create_r2_invite(&label, quota), |this, _, cx| {
            this.friend_field.update(cx, |field, cx| { field.set_value(""); cx.notify(); });
            this.refresh_stats(cx);
        });
    }

    pub fn run_action(&mut self, action: R2Action, checked: bool, cx: &mut Context<Self>) {
        match action {
            R2Action::Revoke { id } => {
                let work = move |core: SharedApp| core.revoke_r2_invite(&id, RevokeClips::from(checked));
                self.run_busy(Busy::Revoke, cx, work, move |this, _, cx| {
                    if checked {
                        cx.emit(CloudflareEvent::ClipsChanged);
                    }
                    this.refresh_stats(cx);
                });
            }
            R2Action::Purge(scope) => {
                let work = move |core: SharedApp| core.delete_all_r2_clips(scope);
                self.run_busy(Busy::Purge(scope), cx, work, |this, _, cx| {
                    cx.emit(CloudflareEvent::ClipsChanged);
                    this.refresh_stats(cx);
                });
            }
        }
    }

    fn ask_purge_mine(&mut self, cx: &mut Context<Self>) {
        self.ask_purge(PurgeScope::Mine, cx);
    }

    fn ask_purge_all(&mut self, cx: &mut Context<Self>) {
        self.ask_purge(PurgeScope::All, cx);
    }

    fn ask_purge(&mut self, scope: PurgeScope, cx: &mut Context<Self>) {
        if !self.configured() || !self.idle() {
            return;
        }
        let Some(stats) = self.stats.ready().cloned() else {
            self.refresh_stats(cx);
            return;
        };
        let (clips, bytes) = match scope {
            PurgeScope::Mine => (stats.clip_count, stats.used_bytes),
            PurgeScope::All => (stats.bucket_clip_count, stats.bucket_used_bytes),
        };
        let count = format!("{} · {}", plural(clips, "clip", "clips"), format_bytes(bytes));
        let spec = match scope {
            PurgeScope::Mine => {
                let friends = if stats.role == Role::Owner { " Your friends' clips stay untouched." } else { "" };
                ConfirmSpec::new("Delete my clips in R2?", "Delete mine").subtitle(format!("You: {count}")).body(format!(
                    "Your clips are deleted from R2 and their cached share links stop working.{friends}"
                ))
            }
            PurgeScope::All => ConfirmSpec::new("Delete everybody's clips in R2?", "Delete everybody's")
                .subtitle(format!("Bucket total: {count}"))
                .body("Every clip in your Cloudflare R2 bucket is deleted — including clips your friends uploaded — and the cached share links stop working."),
        }
        .body("The .mp4 files in your clips folder on this PC are not touched.");
        cx.emit(CloudflareEvent::Confirm { spec, action: R2Action::Purge(scope) });
    }

    // ---- cards ------------------------------------------------------------------------------

    fn invite_import_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let connect = self.action_button("btn-r2-import", "Connect", Busy::Import, (ButtonVariant::Primary, true), cx, Self::import_invite);
        card_row(
            label("Friend invite"),
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w(px(0.0)).child(self.invite_field.clone()))
                .child(connect),
        )
    }

    fn credentials_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let clear = self.action_button("btn-clear-share-key", "Clear", Busy::None, (ButtonVariant::Secondary, self.cfg.has_share_key()), cx, Self::clear_share_key);
        let url_card = card()
            .flex_col()
            .items_start()
            .gap(px(4.0))
            .child(hint_text("Share URL"))
            .child(self.url_field.clone());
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
                    .child(div().flex_1().min_w(px(0.0)).child(self.key_field.clone()))
                    .child(clear),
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
        let color = if self.configured() { TEXT } else { MUTED };
        let status = text_line(self.connection_label(), FS_SM, color);
        let disconnect = self.action_button("btn-r2-disconnect", "Disconnect", Busy::Disconnect, (ButtonVariant::Secondary, self.connected_any()), cx, Self::disconnect);
        card_row(label("Connection"), flex_row_end().child(status).child(disconnect))
    }

    fn storage_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = self.storage();
        let loading = matches!(self.stats, Stats::Loading);
        let refresh = button(
            "btn-r2-refresh",
            if loading { "Refreshing…" } else { "Refresh" },
            ButtonVariant::Secondary,
            ButtonSize::Xs,
            !self.configured() || loading || !self.idle(),
            cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_stats(cx)),
        );
        card_stack()
            .child(inner_row().child(label("R2 storage")).child(
                flex_row_end().child(text_line(view.summary, FS_SM, view.color)).child(refresh),
            ))
            .child(meter("r2-storage-meter", view.fraction))
            .child(div().text_size(px(FS_CAP)).text_color(rgb(MUTED)).child(view.detail))
            .into_any_element()
    }

    fn ttl_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.stats.ready().map(|stats| stats.ttl_seconds);
        let active = current.and_then(|ttl| TTLS.iter().position(|&(_, seconds)| seconds == ttl)).unwrap_or(usize::MAX);
        let options: Vec<(&str, &str)> = TTLS.iter().map(|&(name, _)| (name, name)).collect();
        let control = segmented_control("seg-r2-ttl", &options, active, cx.processor(|this: &mut Self, index, _, cx| {
            if let Some(&(_, seconds)) = TTLS.get(index) {
                this.set_ttl(seconds, cx);
            }
        }));
        let caption = if self.is_friend() { TTL_CAPTION_FRIEND } else { TTL_CAPTION_OWNER };
        let hint = match current {
            Some(ttl) if active == usize::MAX => format!("Custom ({}) · {caption}", fmt_ttl(ttl)),
            _ => caption.to_string(),
        };
        card_stack()
            .child(inner_row().child(label("Auto-delete")).child(control))
            .child(div().text_size(px(FS_CAP)).text_color(rgb(MUTED)).child(hint))
            .into_any_element()
    }

    fn invites_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let quota_options: Vec<SharedString> = QUOTA_OPTIONS.iter().map(|&(_, name)| SharedString::from(name)).collect();
        let quota = select_dropdown(
            "sel-r2-friend-quota",
            &self.quota,
            &quota_options,
            self.quota_index,
            false,
            cx.processor(|this: &mut Self, index, _, cx| {
                this.quota_index = index;
                this.quota.close();
                cx.notify();
            }),
        );
        let create = self.action_button("btn-r2-create-invite", "Create & copy invite", Busy::Invite, (ButtonVariant::Primary, self.configured()), cx, Self::create_invite);
        let form = inner_row().child(label("Friend invites")).child(
            flex_row_end()
                .child(div().flex_1().min_w(px(0.0)).child(self.friend_field.clone()))
                .child(div().w(px(110.0)).flex_shrink_0().child(quota))
                .child(create),
        );
        let friends = self.stats.ready().filter(|stats| stats.role == Role::Owner).map(|stats| stats.friends.as_slice());
        let list: AnyElement = match friends.unwrap_or_default() {
            [] => div().text_size(px(FS_SM)).text_color(rgb(MUTED)).child("No friend invites yet.").into_any_element(),
            friends => div()
                .flex()
                .flex_col()
                .gap_2()
                .children(friends.iter().enumerate().map(|(index, friend)| self.friend_row(index, friend, cx)))
                .into_any_element(),
        };
        card_stack().child(form).child(list).into_any_element()
    }

    /// One friend invite row: name, usage meta and its Revoke button.
    fn friend_row(&self, index: usize, friend: &R2Friend, cx: &mut Context<Self>) -> AnyElement {
        let name: SharedString = if friend.label.trim().is_empty() {
            "Friend".into()
        } else {
            friend.label.clone().into()
        };
        let id = friend.id.clone();
        let revoke = button(
            ElementId::Name(SharedString::from(format!("btn-r2-revoke-{index}"))),
            "Revoke",
            ButtonVariant::Secondary,
            ButtonSize::Xs,
            !self.idle(),
            cx.listener(move |this, _: &ClickEvent, _, cx| {
                let found = this.stats.ready().and_then(|stats| stats.friends.iter().find(|f| f.id == id)).cloned();
                if let Some(friend) = found {
                    ask_revoke(&friend, cx);
                }
            }),
        );
        inner_row()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap_1()
                    .child(div().w_full().truncate().text_size(px(FS_SM)).text_color(rgb(TEXT)).child(name))
                    .child(div().w_full().truncate().text_size(px(FS_CAP)).text_color(rgb(MUTED)).child(friend_meta(friend))),
            )
            .child(revoke)
            .into_any_element()
    }

    fn clear_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let (owner, configured) = (self.is_owner(), self.configured());
        let mine_label = if owner { "Delete my clips" } else { "Delete my clips in R2" };
        let mine_variant = if owner { ButtonVariant::Danger } else { ButtonVariant::DangerSolid };
        let mine = self.action_button("btn-r2-delete-mine", mine_label, Busy::Purge(PurgeScope::Mine), (mine_variant, configured), cx, Self::ask_purge_mine);
        let mut control = flex_row_end().child(hint_text("Local .mp4 files on this PC stay safe.")).child(mine);
        if owner {
            let all = self.action_button("btn-r2-delete-all", "Delete everybody's clips", Busy::Purge(PurgeScope::All), (ButtonVariant::DangerSolid, configured), cx, Self::ask_purge_all);
            control = control.child(all);
        }
        card_row(label("Clear R2"), control)
    }
}

impl Render for CloudflareView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.blur.is_none() {
            let handle = self.url_field.read(cx).focus_handle().clone();
            self.blur = Some(cx.on_blur(&handle, window, |this, _, cx| this.commit_share_url(cx)));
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
            let focused = |field: &gpui::Entity<TextField>| field.read(cx).focus_handle().is_focused(window);
            match event.keystroke.key.as_str() {
                "enter" if focused(&this.key_field) => this.commit_share_key(cx),
                "enter" if focused(&this.invite_field) => this.import_invite(cx),
                "enter" if focused(&this.friend_field) => this.create_invite(cx),
                "enter" | "escape" if focused(&this.url_field) => this.commit_share_url(cx),
                _ => return,
            }
            cx.stop_propagation();
        }))
    }
}
