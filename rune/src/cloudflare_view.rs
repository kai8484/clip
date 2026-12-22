use crate::{
    modals::ConfirmAction,
    shell::{button, label, ShellView},
    theme::*,
    widgets::{self, card_label, card_subtitle, sized_button, Button::*, ButtonSize::Xs},
};
use clip::{
    app::{runtime::SharedApp, state::FrontendConfig},
    share::{PurgeScope, R2Stats, Role},
};
use rune::{col, el, row, Color, El, InputBudget, ScrollSpec, SecretInput, TextEdit};
#[derive(Default)]
pub struct CloudflareView {
    url: TextEdit,
    key: SecretInput,
    invite: TextEdit,
    friend: TextEdit,
    quota: usize,
    stats: Option<R2Stats>,
    busy: Option<&'static str>,
    message: Option<String>,
    /// A refresh was requested while another cloud task was still running; holds `check_links`.
    refresh_pending: Option<bool>,
    revision: u64,
}
fn size(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2} GB", n as f64 / 1e9)
    } else {
        format!("{:.2} MB", n as f64 / 1e6)
    }
}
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
impl ShellView {
    pub fn open_cloud(&mut self) {
        if let Some(c) = &self.config {
            self.cloud.url = TextEdit::new(c.share_url.clone());
            self.cloud.key = SecretInput::empty()
                .single_line()
                .with_input_budget(InputBudget::chars(200));
        }
        // Show the stats cached at app load (or by an earlier fetch); only fetch when none exist.
        if self.cloud.stats.is_none() && self.cloud.busy.is_none() {
            self.refresh_cloud(true)
        }
    }
    /// Fetches R2 storage stats now, queued behind the current cloud task if one is running.
    /// `check_links` also looks for shared clips that disappeared online.
    pub fn refresh_cloud(&mut self, check_links: bool) {
        if self.core.is_none() || self.handle.is_none() {
            return;
        }
        if !self
            .config
            .as_ref()
            .is_some_and(|c| c.has_share_key() && !c.share_url.is_empty())
        {
            self.cloud.refresh_pending = None;
            return;
        }
        if self.cloud.busy.is_some() {
            let pending = self.cloud.refresh_pending.unwrap_or(false);
            self.cloud.refresh_pending = Some(pending || check_links);
            return;
        }
        self.cloud.refresh_pending = None;
        self.cloud_task(
            "Checking connection…",
            move |c| c.get_r2_stats(check_links),
            |s, stats| s.cloud.stats = Some(stats),
        )
    }
    fn cloud_task<T: Send + 'static>(
        &mut self,
        status: &'static str,
        work: impl FnOnce(SharedApp) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) + Send + 'static,
    ) {
        if self.cloud.busy.is_some() {
            return;
        }
        self.cloud.busy = Some(status);
        let rev = self.cloud.revision;
        self.background(work, move |s, r| {
            if s.cloud.revision != rev {
                return;
            }
            s.cloud.busy = None;
            match r {
                Ok(v) => done(s, v),
                Err(e) => s.cloud.message = Some(e),
            }
            if let Some(check_links) = s.cloud.refresh_pending.take() {
                s.refresh_cloud(check_links);
            }
        })
    }
    fn credentials(
        &mut self,
        work: impl FnOnce(SharedApp) -> Result<FrontendConfig, String> + Send + 'static,
    ) {
        self.cloud.revision += 1;
        let rev = self.cloud.revision;
        self.cloud.stats = None;
        self.cloud.busy = Some("Saving…");
        self.cloud.message = None;
        self.cloud.refresh_pending = None;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        self.enqueue(move |core| {
            let result = work(core);
            handle.update(move |s, _| {
                if rev != s.cloud.revision {
                    return;
                }
                s.cloud.busy = None;
                match result {
                    Ok(cfg) => {
                        if s.cloud.url.text.trim() != cfg.share_url {
                            s.cloud.url = TextEdit::new(cfg.share_url.clone())
                        }
                        s.config = Some(cfg);
                        s.cloud.invite = TextEdit::default();
                        s.refresh_cloud(true);
                        s.refresh()
                    }
                    Err(e) => s.cloud.message = Some(e),
                }
            });
            Ok(())
        })
    }
    pub fn save_url(&mut self) {
        let url = self.cloud.url.text.trim().to_owned();
        if self.config.as_ref().is_some_and(|c| c.share_url != url) {
            self.credentials(move |c| c.set_share_url(&url))
        }
    }
    fn save_key(&mut self) {
        let key = self.cloud.key.expose_secret(|k| k.trim().to_owned());
        if !key.is_empty() {
            self.cloud.key.take_secret();
            self.cloud.key.set_revealed(false);
            self.credentials(move |c| c.set_share_key(&key))
        }
    }
    pub fn cloud_enter(&mut self) {
        if self.cloud.invite.focused {
            self.connect_invite()
        } else if self.cloud.friend.focused {
            self.create_invite()
        } else if self.cloud.key.is_focused() {
            self.save_key()
        } else if self.cloud.url.focused {
            self.save_url()
        }
    }
    fn connect_invite(&mut self) {
        if self.cloud.busy.is_some() {
            return;
        }
        let code = self.cloud.invite.text.trim().to_owned();
        if code.is_empty() {
            self.cloud.message = Some("Paste an invite code first".into())
        } else {
            self.credentials(move |c| c.import_cf_invite(&code))
        }
    }
    fn create_invite(&mut self) {
        if !self
            .cloud
            .stats
            .as_ref()
            .is_some_and(|st| st.role == Role::Owner)
        {
            return;
        }
        let name = self.cloud.friend.text.trim().to_owned();
        if name.is_empty() {
            self.cloud.message = Some("Enter a friend name".into());
            return;
        }
        let quota = QUOTA_OPTIONS[self.cloud.quota].0;
        self.cloud_task(
            "Creating invite…",
            move |c| c.create_r2_invite(&name, quota),
            |s, _| {
                s.cloud.friend = TextEdit::default();
                s.cloud.message = Some("Invite copied to clipboard".into());
                s.refresh_cloud(false)
            },
        )
    }
    pub fn cloud_view(&self) -> El {
        let Some(cfg) = &self.config else {
            return label("Loading…");
        };
        let d = &self.cloud;
        let saved = cfg.has_share_key();
        let configured = saved && !cfg.share_url.is_empty();
        let busy = d.busy.is_some();
        let checking = d.busy == Some("Checking connection…");
        let loading = checking && d.stats.is_none();
        let refreshing = checking && d.stats.is_some();
        let muted = Color::srgb(MUTED);
        let line = || row().w_full().center_y().gap(GAP);
        let group = || col().w_full().gap(CARD_GAP);
        let mut page = col()
            .key("cloud-page")
            .w_full()
            .padding(PAGE_PAD)
            .gap(CARD_GAP);
        if !configured {
            page = page.child(
                widgets::card()
                    .child(card_label("Friend invite"))
                    .child(
                        widgets::text_input(&d.invite, |s: &mut Self| &mut s.cloud.invite)
                            .placeholder("Paste clip-cf:... invite code", muted)
                            .grow(1.)
                            .on_submit(|s: &mut Self, _| s.connect_invite()),
                    )
                    .child(sized_button(
                        "Connect",
                        Primary,
                        Xs,
                        busy,
                        Self::connect_invite,
                    )),
            );
        }
        let half = || widgets::card().w(0.).min_w(0.).grow(1.);
        let url = half().child(
            group().child(card_subtitle("Share URL")).child(
                widgets::text_input(&d.url, |s: &mut Self| &mut s.cloud.url)
                    .placeholder("https://clips.yourdomain.com", muted)
                    .w_full()
                    .on_focus_lost(|s: &mut Self, _| s.save_url())
                    .on_submit(|s: &mut Self, _| s.save_url()),
            ),
        );
        let key = half().child(
            group().child(card_subtitle("Upload key")).child(
                line()
                    .child(
                        widgets::single_line_input(
                            rune::secret_input(&d.key, style(FS_MD))
                                .on_secret_edit(|s: &mut Self| &mut s.cloud.key)
                                .placeholder(
                                    if saved {
                                        "Configured (enter a new key to replace)"
                                    } else {
                                        "Secret upload key"
                                    },
                                    muted,
                                )
                                .on_focus_lost(|s: &mut Self, _| s.save_key())
                                .on_submit(|s: &mut Self, _| s.save_key()),
                        )
                        .w(0.)
                        .min_w(0.)
                        .grow(1.),
                    )
                    .child(widgets::reveal_button(
                        d.key.is_revealed(),
                        |s: &mut Self| {
                            s.cloud.key.toggle_visibility();
                        },
                    ))
                    .child(sized_button(
                        "Clear",
                        Secondary,
                        Xs,
                        busy || !saved,
                        |s: &mut Self| {
                            s.cloud.key.take_secret();
                            s.cloud.key.set_revealed(false);
                            s.credentials(|c| c.set_share_key(""))
                        },
                    )),
            ),
        );
        page = page.child(line().gap(CARD_GAP).child(url).child(key));
        let identity = match &d.stats {
            Some(st) if st.role == Role::Owner => "Connected as Owner".to_owned(),
            Some(st) => format!(
                "Connected as Friend ({})",
                st.label
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .unwrap_or("invite")
            ),
            None if configured && loading => "Checking connection…".into(),
            None if configured => "Connection unverified".into(),
            None if saved || !cfg.share_url.is_empty() => {
                "Not connected — set both Share URL and Upload key".into()
            }
            None => "Not connected".into(),
        };
        page = page.child(
            widgets::card()
                .child(card_label("Connection"))
                .child(el().grow(1.))
                .child(card_subtitle(identity))
                .child(sized_button(
                    "Disconnect",
                    Secondary,
                    Xs,
                    busy || (!saved && cfg.share_url.is_empty()),
                    |s: &mut Self| {
                        s.cloud.key.take_secret();
                        s.cloud.key.set_revealed(false);
                        s.credentials(|c| c.disconnect_r2())
                    },
                )),
        );
        if let Some(m) = &d.message {
            page = page.child(button(m, Ghost, |s| s.cloud.message = None))
        }
        if let Some(status) = d.busy.filter(|_| !loading && !refreshing) {
            page = page.child(card_subtitle(status));
        }
        let owner = d.stats.as_ref().is_some_and(|st| st.role == Role::Owner);
        let (summary, caption, fraction) = if loading {
            ("Loading…".into(), "Reading bucket usage…".into(), 0.)
        } else if let Some(st) = &d.stats {
            let (used, total, kind) = if !owner && st.quota_bytes > 0 {
                (st.used_bytes, st.quota_bytes, "Personal quota")
            } else {
                (
                    st.bucket_used_bytes,
                    if st.free_tier_bytes == 0 {
                        10_000_000_000
                    } else {
                        st.free_tier_bytes
                    },
                    "Bucket free tier",
                )
            };
            (
                format!("{kind} · {} of {}", size(used), size(total)),
                format!(
                    "Your clips · {} ({})    Bucket · {} clips",
                    st.clip_count,
                    size(st.used_bytes),
                    st.bucket_clip_count
                ),
                (used as f32 / total as f32).min(1.),
            )
        } else if configured {
            ("Unavailable".into(), "Refresh to retry.".into(), 0.)
        } else {
            (
                "Not connected".into(),
                "Connect Cloudflare R2 to see storage usage.".into(),
                0.,
            )
        };
        page = page.child(
            widgets::card().child(
                group()
                    .child(
                        line()
                            .child(card_label("R2 storage"))
                            .child(el().grow(1.))
                            .child(card_subtitle(summary))
                            .child(sized_button(
                                if loading || refreshing { "Refreshing…" } else { "Refresh" },
                                Secondary,
                                Xs,
                                busy || !configured,
                                |s: &mut Self| {
                                    s.cloud.message = None;
                                    s.refresh_cloud(true)
                                },
                            )),
                    )
                    .child(widgets::meter(WINDOW_WIDTH - 2. * PAGE_PAD - 22., fraction))
                    .child(card_subtitle(caption)),
            ),
        );
        let ttl = d.stats.as_ref().map(|st| st.ttl_seconds);
        let active = TTLS
            .iter()
            .position(|p| Some(p.1) == ttl)
            .unwrap_or(usize::MAX);
        let mut caption=if d.stats.is_some()&&!owner{"Applies only to your clips in R2 — does not change the owner's or other friends' settings."}else{"Applies only to your clips in R2: expired clips stop loading right away, and an hourly sweep deletes them."}.to_owned();
        if let Some(t) = ttl.filter(|_| active == usize::MAX) {
            caption = format!("Custom ({}) · {caption}", fmt_ttl(t));
        }
        let disabled = busy || !configured;
        let control =
            widgets::segmented_control(&TTLS.map(|p| p.0), active, move |s: &mut Self, i| {
                if disabled {
                    return;
                }
                s.cloud_task(
                    "Saving retention…",
                    move |c| c.set_r2_ttl(TTLS[i].1),
                    |s, v| {
                        if let Some(stats) = &mut s.cloud.stats {
                            stats.ttl_seconds = v
                        } else {
                            s.refresh_cloud(true)
                        }
                    },
                )
            })
            .disabled(disabled)
            .opacity(if disabled { 0.5 } else { 1. });
        page = page.child(
            widgets::card().child(
                group()
                    .child(
                        line()
                            .child(card_label("Auto-delete"))
                            .child(el().grow(1.))
                            .child(control),
                    )
                    .child(card_subtitle(caption)),
            ),
        );
        if let Some(st) = d.stats.as_ref().filter(|_| owner) {
            let mut friends = group().child(
                line()
                    .child(card_label("Friend invites"))
                    .child(
                        widgets::text_input(&d.friend, |s: &mut Self| &mut s.cloud.friend)
                            .placeholder("Friend name", muted)
                            .w(0.)
                            .grow(1.)
                            .on_submit(|s: &mut Self, _| s.create_invite()),
                    )
                    .child(widgets::segmented_control(
                        &QUOTA_OPTIONS.map(|p| p.1),
                        d.quota,
                        |s: &mut Self, i| s.cloud.quota = i,
                    ))
                    .child(sized_button(
                        "Create & copy invite",
                        Primary,
                        Xs,
                        busy,
                        Self::create_invite,
                    )),
            );
            if st.friends.is_empty() {
                friends = friends.child(card_subtitle("No friend invites yet."));
            }
            for f in &st.friends {
                let action = ConfirmAction::Revoke {
                    id: f.id.clone(),
                    friend: f.label.clone(),
                    has_clips: f.clip_count > 0,
                };
                let quota = if f.quota_bytes == 0 {
                    "No limit".into()
                } else {
                    size(f.quota_bytes)
                };
                friends = friends.child(
                    line()
                        .child(label(f.label.clone()))
                        .child(el().grow(1.))
                        .child(label(format!(
                            "{} clips · {} / {} · Auto-delete {}",
                            f.clip_count,
                            size(f.used_bytes),
                            quota,
                            fmt_ttl(f.ttl_seconds)
                        )))
                        .child(sized_button(
                            "Revoke",
                            DestructiveGhost,
                            Xs,
                            busy,
                            move |s: &mut Self| s.confirm(action.clone()),
                        )),
                )
            }
            page = page.child(widgets::card().child(friends));
        }
        let mut clear = widgets::card()
            .child(card_label("Clear R2"))
            .child(el().grow(1.))
            .child(card_subtitle(
                "Only removes clips from R2; local files are kept.",
            ))
            .child(sized_button(
                if owner {
                    "Delete my clips"
                } else {
                    "Delete my clips in R2"
                },
                if owner { DestructiveGhost } else { SolidDanger },
                Xs,
                disabled,
                |s: &mut Self| s.confirm(ConfirmAction::Purge(PurgeScope::Mine)),
            ));
        if owner {
            clear = clear.child(sized_button(
                "Delete everybody's clips",
                SolidDanger,
                Xs,
                disabled,
                |s: &mut Self| s.confirm(ConfirmAction::Purge(PurgeScope::All)),
            ))
        }
        col()
            .grow(1.)
            .w_full()
            .scroll(ScrollSpec::default())
            .child(self.measure_page(page.child(clear), 0))
    }
}
