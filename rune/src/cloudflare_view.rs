use crate::{
    modals::ConfirmAction,
    shell::{button, label, ShellView},
    theme::*,
    widgets::{self, Button::*},
};
use clip::{
    app::{runtime::SharedApp, state::FrontendConfig},
    share::{PurgeScope, R2Stats, Role},
};
use rune::{col, el, Color, El, InputBudget, ScrollSpec, SecretInput, TextEdit};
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
        if self.cloud.busy.is_none() {
            self.refresh_cloud()
        }
    }
    pub fn refresh_cloud(&mut self) {
        if !self
            .config
            .as_ref()
            .is_some_and(|c| c.has_share_key() && !c.share_url.is_empty())
        {
            return;
        }
        self.cloud_task(
            "Checking connection…",
            |c| c.get_r2_stats(),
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
                        s.refresh_cloud();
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
        if self.cloud.key.is_focused() {
            self.save_key()
        } else if self.cloud.url.focused {
            self.save_url()
        }
    }
    fn create_invite(&mut self) {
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
                s.refresh_cloud()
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
        let mut page = col()
            .grow(1.)
            .w_full()
            .scroll(ScrollSpec::default())
            .px(12.)
            .py(10.)
            .gap(GAP);
        if !configured {
            page = page.child(
                widgets::card()
                    .child(label("Invite code"))
                    .child(
                        widgets::text_input(&d.invite, |s: &mut Self| &mut s.cloud.invite).grow(1.),
                    )
                    .child(button("Import invite", Primary, |s| {
                        let code = s.cloud.invite.text.trim().to_owned();
                        if code.is_empty() {
                            s.cloud.message = Some("Paste an invite code first".into())
                        } else {
                            s.credentials(move |c| c.import_cf_invite(&code))
                        }
                    })),
            )
        }
        page = page
            .child(
                widgets::card().child(label("Share URL")).child(
                    widgets::text_input(&d.url, |s: &mut Self| &mut s.cloud.url)
                        .grow(1.)
                        .on_focus_lost(|s: &mut Self, _| s.save_url())
                        .on_submit(|s: &mut Self, _| s.save_url()),
                ),
            )
            .child(
                widgets::card()
                    .child(label(if saved {
                        "Upload key (saved)"
                    } else {
                        "Upload key"
                    }))
                    .child(
                        rune::secret_input(&d.key, style(FS_MD))
                            .on_secret_edit(|s: &mut Self| &mut s.cloud.key)
                            .on_submit(|s: &mut Self, _| s.save_key())
                            .grow(1.)
                            .h(30.)
                            .px(8.)
                            .fill(Color::srgb(CONTROL))
                            .color(Color::srgb(TEXT)),
                    )
                    .child(button(
                        if d.key.is_revealed() { "Hide" } else { "Show" },
                        Ghost,
                        |s| {
                            s.cloud.key.toggle_visibility();
                        },
                    ))
                    .child(button("Save key", Primary, Self::save_key))
                    .child(button("Clear key", Ghost, |s| {
                        s.cloud.key.take_secret();
                        s.credentials(|c| c.set_share_key(""))
                    }))
                    .child(button("Disconnect", Secondary, |s| {
                        s.cloud.key.take_secret();
                        s.credentials(|c| c.disconnect_r2())
                    })),
            );
        if let Some(m) = &d.message {
            page = page.child(button(m, Ghost, |s| s.cloud.message = None))
        }
        if let Some(status) = d.busy {
            return page.child(label(status));
        }
        let identity = match &d.stats {
            Some(st) if st.role == Role::Owner => "Connected as Owner".to_string(),
            Some(st) => format!(
                "Connected as Friend ({})",
                st.label.as_deref().unwrap_or("invite")
            ),
            None if configured => "Connection unverified".into(),
            None => "Not connected · Set both Share URL and upload key".into(),
        };
        page = page.child(
            widgets::card()
                .child(label(identity))
                .child(el().grow(1.))
                .child(button("Refresh", Secondary, |s| {
                    s.cloud.message = None;
                    s.refresh_cloud()
                })),
        );
        let Some(st) = &d.stats else { return page };
        let owner = st.role == Role::Owner;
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
        page = page
            .child(
                widgets::card()
                    .child(
                        col()
                            .gap(4.)
                            .child(label(format!("{kind} · {} of {}", size(used), size(total))))
                            .child(widgets::meter(260., (used as f32 / total as f32).min(1.))),
                    )
                    .child(label(format!(
                        "Your clips · {} ({})    Bucket · {} clips",
                        st.clip_count,
                        size(st.used_bytes),
                        st.bucket_clip_count
                    ))),
            )
            .child(widgets::card().child(label("Auto-delete my clips")).child(
                widgets::segmented_control(
                    &TTLS.map(|p| p.0),
                    TTLS.iter().position(|p| p.1 == st.ttl_seconds).unwrap_or(6),
                    |s: &mut Self, i| {
                        s.cloud_task(
                            "Saving retention…",
                            move |c| c.set_r2_ttl(TTLS[i].1),
                            |s, v| {
                                if let Some(stats) = &mut s.cloud.stats {
                                    stats.ttl_seconds = v
                                }
                            },
                        )
                    },
                ),
            ));
        if owner {
            page = page.child(
                widgets::card()
                    .child(label("Friend name"))
                    .child(
                        widgets::text_input(&d.friend, |s: &mut Self| &mut s.cloud.friend).grow(1.),
                    )
                    .child(widgets::segmented_control(
                        &QUOTA_OPTIONS.map(|p| p.1),
                        d.quota,
                        |s: &mut Self, i| s.cloud.quota = i,
                    ))
                    .child(button("Create invite", Primary, Self::create_invite)),
            );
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
                page = page.child(
                    widgets::card()
                        .child(label(f.label.clone()))
                        .child(el().grow(1.))
                        .child(label(format!(
                            "{} clips · {} / {} · Auto-delete {}",
                            f.clip_count,
                            size(f.used_bytes),
                            quota,
                            fmt_ttl(f.ttl_seconds)
                        )))
                        .child(button("Revoke", Danger, move |s| s.confirm(action.clone()))),
                )
            }
        }
        let mut clear = widgets::card()
            .child(label("Cloud storage"))
            .child(el().grow(1.))
            .child(button("Delete my clips", Danger, |s| {
                s.confirm(ConfirmAction::Purge(PurgeScope::Mine))
            }));
        if owner {
            clear = clear.child(button("Delete everybody’s clips", Danger, |s| {
                s.confirm(ConfirmAction::Purge(PurgeScope::All))
            }))
        }
        page.child(clear)
    }
}
