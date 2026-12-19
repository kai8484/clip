use crate::{
    icons::Icon,
    shell::{label, ShellView},
    theme::*,
    trimmer_view::TrimmerView,
    widgets,
};
use clip::{
    app::clips::ClipEntry,
    mf::RATE,
    trim::{ClipPlayerReader, DecodedFrame, WasapiAudioOut},
};
use rune::{col, el, row, AppHandle, Color as C, El, Key, Pixels};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
const AUDIO_HEADROOM_MS: f64 = 60.;
#[derive(Clone, Copy)]
enum PlaybackCommand {
    Play,
    Pause,
    Seek(u64, u64),
    SetMuted(bool),
    SetVolume(f32),
    SetRange(u64, u64),
    Stop,
}

struct Player {
    duration_ms: u64,
    in_ms: u64,
    out_ms: u64,
    playhead_ms: u64,
    playing: bool,
    muted: bool,
    volume: f32,
    next: Option<DecodedFrame>,
    anchor: Instant,
    anchor_ms: u64,
    audio_buf: Vec<i16>,
    audio_pos: usize,
    audio_queued_ms: f64,
    audio_clock: Instant,
}

impl Player {
    fn new(duration_ms: u64) -> Self {
        let now = Instant::now();
        Self {
            duration_ms,
            in_ms: 0,
            out_ms: duration_ms,
            playhead_ms: 0,
            playing: false,
            muted: false,
            volume: 1.0,
            next: None,
            anchor: now,
            anchor_ms: 0,
            audio_buf: Vec::new(),
            audio_pos: 0,
            audio_queued_ms: 0.0,
            audio_clock: now,
        }
    }

    fn send_frame(tx: &Output, frame: DecodedFrame) {
        tx.frame(frame);
    }
    fn clear_audio_buf(&mut self) {
        self.audio_buf.clear();
        self.audio_pos = 0;
        self.audio_queued_ms = 0.0;
        self.audio_clock = Instant::now();
    }

    fn service_audio(&mut self, reader: &mut ClipPlayerReader, audio: &mut Option<WasapiAudioOut>) {
        let Some(out) = audio.as_mut() else { return };
        let elapsed = self.audio_clock.elapsed().as_secs_f64() * 1000.0;
        self.audio_clock = Instant::now();
        self.audio_queued_ms = (self.audio_queued_ms - elapsed).max(0.0);
        if self.audio_queued_ms > AUDIO_HEADROOM_MS {
            return;
        }
        out.set_muted(self.muted);
        out.set_volume(self.volume);
        if self.audio_pos >= self.audio_buf.len() {
            self.audio_buf.clear();
            self.audio_pos = 0;
            match reader.read_audio_chunk() {
                Ok(Some(pcm)) => self.audio_buf = pcm,
                Ok(None) | Err(_) => return,
            }
        }
        if let Ok(frames) = out.write_pcm(&self.audio_buf[self.audio_pos..]) {
            if frames > 0 {
                self.audio_pos = (self.audio_pos + frames * 2).min(self.audio_buf.len());
                self.audio_queued_ms += frames as f64 * 1000.0 / RATE as f64;
            }
        }
    }

    fn seek(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        target: u64,
        tx: &Output,
    ) -> Result<(), String> {
        let target = target.min(self.duration_ms);
        reader.seek(target)?;
        if let Some(out) = audio.as_mut() {
            let _ = out.flush();
        }
        self.clear_audio_buf();
        self.next = None;
        self.playhead_ms = target;
        self.anchor_ms = target;

        let mut before: Option<DecodedFrame> = None;
        let mut after: Option<DecodedFrame> = None;
        while let Some(frame) = reader.read_video_frame()? {
            if tx.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if frame.pts_ms < target {
                if let Some(old) = before.replace(frame) {
                    reader.recycle_frame(old.bgra);
                }
            } else {
                after = Some(frame);
                break;
            }
        }
        self.anchor = Instant::now();
        self.next = after;
        if let Some(frame) = if self.next.as_ref().is_some_and(|f| {
            f.pts_ms.abs_diff(target)
                <= before
                    .as_ref()
                    .map_or(u64::MAX, |b| b.pts_ms.abs_diff(target))
        }) {
            self.next.take()
        } else {
            before.or_else(|| self.next.take())
        } {
            Self::send_frame(tx, frame);
        }
        Ok(())
    }

    fn pause(&mut self, audio: &mut Option<WasapiAudioOut>) {
        if !self.playing {
            return;
        }
        self.playing = false;
        if let Some(out) = audio.as_mut() {
            let _ = out.stop();
            let _ = out.flush();
        }
        self.audio_queued_ms = 0.0;
        self.audio_clock = Instant::now();
    }

    fn advance(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &Output,
    ) -> Result<(), String> {
        let now_ms = self.anchor_ms + self.anchor.elapsed().as_millis() as u64;
        if self.next.is_none() && now_ms < self.out_ms {
            reader.recycle_frame(std::mem::take(&mut *tx.spare.lock().unwrap()));
            self.next = reader.read_video_frame()?;
        }
        if now_ms >= self.out_ms || self.next.is_none() {
            if tx.editor {
                return self.seek(reader, audio, self.in_ms, tx);
            }
            self.pause(audio);
            self.playhead_ms = self.duration_ms;
            let generation = tx.generation.get();
            tx.update(move |v| {
                if v.dragging || generation != v.generation { return; }
                v.playing = false;
                v.pos = v.duration;
            });
            return Ok(());
        }
        if self
            .next
            .as_ref()
            .is_some_and(|frame| frame.pts_ms <= now_ms)
        {
            if let Some(frame) = self.next.take() {
                self.playhead_ms = frame.pts_ms;
                Self::send_frame(tx, frame);
            }
            self.service_audio(reader, audio);
            return Ok(());
        }
        let wait = self
            .next
            .as_ref()
            .map_or(5, |frame| frame.pts_ms.saturating_sub(now_ms))
            .clamp(1, 12);
        self.service_audio(reader, audio);
        std::thread::sleep(Duration::from_millis(wait));
        Ok(())
    }

    /// Applies one command, deferring `Seek` into `pending_seek` so rapid scrub drags coalesce
    /// into a single decode at the latest playhead position.
    fn apply(
        &mut self,
        command: PlaybackCommand,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &Output,
        pending_seek: &mut Option<u64>,
    ) -> bool {
        match command {
            PlaybackCommand::Seek(target, generation) => {
                tx.generation.set(generation);
                *pending_seek = Some(target);
            }
            PlaybackCommand::Play => {
                if !self.playing {
                    if let Some(target) = pending_seek.take() {
                        if let Err(e) = self.seek(reader, audio, target, tx) {
                            tx.fail(e);
                            return true;
                        }
                    } else if self.playhead_ms < self.in_ms || self.playhead_ms >= self.out_ms {
                        if let Err(e) = self.seek(reader, audio, self.in_ms, tx) {
                            tx.fail(e);
                            return true;
                        }
                    } else {
                        self.anchor = Instant::now();
                        self.anchor_ms = self.playhead_ms;
                    }
                    self.playing = true;
                    if let Some(out) = audio.as_mut() {
                        out.set_muted(self.muted);
                        out.set_volume(self.volume);
                        let _ = out.start();
                    }
                }
            }
            PlaybackCommand::Pause => self.pause(audio),
            PlaybackCommand::SetMuted(muted) => {
                self.muted = muted;
                if let Some(out) = audio.as_mut() {
                    out.set_muted(muted);
                }
            }
            PlaybackCommand::SetVolume(volume) => {
                self.volume = volume.clamp(0.0, 1.0);
                if let Some(out) = audio.as_mut() {
                    out.set_volume(self.volume);
                }
            }
            PlaybackCommand::SetRange(in_ms, out_ms) => {
                self.in_ms = in_ms;
                self.out_ms = out_ms.max(in_ms);
            }
            PlaybackCommand::Stop => return false,
        }
        true
    }

    fn flush_seek(
        &mut self,
        target: u64,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &Output,
    ) {
        if let Err(e) = self.seek(reader, audio, target, tx) {
            tx.fail(e);
            return;
        }
        if self.playing {
            if let Some(out) = audio.as_mut() {
                out.set_muted(self.muted);
                out.set_volume(self.volume);
                let _ = out.start();
            }
        }
    }
}

/// Drains every queued command, deferring seeks so rapid scrub drags decode only the latest
/// frame. Returns whether the channel closed (or `Stop` arrived) and the latest seek target.
fn drain_commands(
    player: &mut Player,
    reader: &mut ClipPlayerReader,
    audio: &mut Option<WasapiAudioOut>,
    tx: &Output,
    rx: &Receiver<PlaybackCommand>,
) -> (bool, Option<u64>) {
    let mut pending_seek = None;
    loop {
        match rx.try_recv() {
            Ok(cmd) if !player.apply(cmd, reader, audio, tx, &mut pending_seek) => {
                return (true, pending_seek)
            }
            Ok(_) => {}
            Err(TryRecvError::Disconnected) => return (true, pending_seek),
            Err(TryRecvError::Empty) => return (false, pending_seek),
        }
    }
}

fn run_player(path: &Path, rx: &Receiver<PlaybackCommand>, tx: &Output, stop: &AtomicBool) {
    let mut reader = match if tx.editor {
        ClipPlayerReader::open_scaled(path, 960)
    } else {
        ClipPlayerReader::open_scaled(path, 720)
    } {
        Ok(reader) => reader,
        Err(e) => {
            tx.fail(e);
            return;
        }
    };
    let mut audio = reader
        .has_audio()
        .then(|| WasapiAudioOut::new().ok())
        .flatten();
    let duration = reader.duration_ms();
    let mut player = Player::new(duration);
    tx.update(move |v| v.duration = duration);
    if let Err(e) = player.seek(&mut reader, &mut audio, 0, tx) {
        tx.fail(e);
    }

    while !stop.load(Ordering::Relaxed) {
        let (exit, mut pending_seek) = drain_commands(&mut player, &mut reader, &mut audio, tx, rx);
        if exit {
            break;
        }
        if let Some(target) = pending_seek.take() {
            player.flush_seek(target, &mut reader, &mut audio, tx);
            continue;
        }
        if player.playing {
            if let Err(e) = player.advance(&mut reader, &mut audio, tx) {
                tx.fail(e);
                player.pause(&mut audio);
            }
            continue;
        }
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(cmd) => {
                if !player.apply(cmd, &mut reader, &mut audio, tx, &mut pending_seek) {
                    break;
                }
                if let Some(target) = pending_seek {
                    player.flush_seek(target, &mut reader, &mut audio, tx);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    player.pause(&mut audio);
}

pub fn rgba(mut f: DecodedFrame) -> DecodedFrame {
    for p in f.bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    f
}
struct Output {
    handle: AppHandle<ShellView>,
    editor: bool,
    stop: Arc<AtomicBool>,
    // Stamp frames when the decoder consumes a seek, before the UI callback runs.
    generation: std::cell::Cell<u64>,
    spare: Arc<std::sync::Mutex<Vec<u8>>>,
    latest: Arc<std::sync::Mutex<Option<(u64, DecodedFrame)>>>,
}
impl Output {
    fn update(&self, f: impl FnOnce(&mut PlayerView) + Send + 'static) {
        let stop = self.stop.clone();
        self.handle.update(move |s, _| {
            if !stop.load(Ordering::Relaxed) {
                if let Some(v) = s.media() {
                    f(v)
                }
            }
        })
    }
    fn fail(&self, e: String) {
        self.update(move |v| {
            v.seeking = false;
            v.error = Some(e);
            v.playing = false
        })
    }
    // Keep just the newest frame if the UI falls behind the decoder.
    fn frame(&self, f: DecodedFrame) {
        let f = rgba(f);
        let replaced = self.latest.lock().unwrap().replace((self.generation.get(), f));
        if let Some((_, old)) = replaced {
            *self.spare.lock().unwrap() = old.bgra;
            return;
        }
        let latest = self.latest.clone();
        let spare = self.spare.clone();
        let editor = self.editor;
        self.update(move |v| {
            let Some((generation, f)) = latest.lock().unwrap().take() else {
                return;
            };
            // During a fast drag the decoder may always be one seek behind.
            // Show its newest frame without moving the pointer's target. Once
            // released, only the final generation can update the preview.
            if v.dragging || generation == v.generation {
                if !editor || (!v.dragging && !v.seeking) {
                    v.pos = f.pts_ms;
                }
                if generation == v.generation {
                    v.seeking = false;
                }
                v.opening = false;
                let old = v.pixels.replace(f.width, f.height, f.bgra);
                *spare.lock().unwrap() = old;
            }
        })
    }
}

pub struct PlayerView {
    pub clip: ClipEntry,
    pub duration: u64,
    pub pos: u64,
    opening: bool,
    pub pixels: Pixels,
    generation: u64,
    pub seeking: bool,
    pub dragging: bool,
    playing: bool,
    volume: f32,
    muted: bool,
    popover: bool,
    error: Option<String>,
    tx: Sender<PlaybackCommand>,
    pub stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Drop for PlayerView {
    fn drop(&mut self) {
        self.shutdown();
    }
}
impl PlayerView {
    pub fn new(s: &ShellView, clip: ClipEntry, editor: bool) -> Self {
        let (volume, muted) = s
            .core
            .as_ref()
            .map_or((1., true), |core| core.player_audio());
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let mut v = Self {
            duration: clip.duration_ms.unwrap_or(0),
            clip,
            pos: 0,
            opening: true,
            pixels: Pixels::from_rgba(1, 1, vec![0; 4]),
            generation: 0,
            seeking: false,
            dragging: false,
            playing: false,
            volume,
            muted,
            popover: false,
            error: None,
            tx,
            stop: stop.clone(),
            thread: None,
        };
        let Some(handle) = s.handle.clone() else {
            v.opening = false;
            match ClipPlayerReader::poster_scaled(Path::new(&v.clip.path), 720) {
                Ok((duration, frame)) => {
                    v.duration = duration;
                    v.pixels = Pixels::from_rgba(frame.width, frame.height, rgba(frame).bgra)
                }
                Err(e) => v.error = Some(e),
            }
            return v;
        };
        let output = Output {
            handle,
            editor,
            stop: stop.clone(),
            generation: Default::default(),
            spare: Default::default(),
            latest: Default::default(),
        };
        let path = v.clip.path.clone();
        let thread =
            std::thread::spawn(move || run_player(Path::new(&path), &rx, &output, &output.stop));
        v.thread = Some(thread);
        v.playing = !editor;
        v.audio();
        if !editor {
            v.send(PlaybackCommand::Play)
        }
        v
    }
    pub fn shutdown(&mut self) -> Option<JoinHandle<()>> {
        self.stop.store(true, Ordering::Relaxed);
        self.send(PlaybackCommand::Stop);
        self.playing = false;
        self.thread.take()
    }
    fn send(&self, c: PlaybackCommand) {
        let _ = self.tx.send(c);
    }
    fn audio(&self) {
        self.send(PlaybackCommand::SetVolume(self.volume));
        self.send(PlaybackCommand::SetMuted(self.muted))
    }
    pub fn range(&self, a: u64, b: u64) {
        self.send(PlaybackCommand::SetRange(a, b))
    }
    pub fn seek(&mut self, t: u64) {
        self.pos = t.min(self.duration);
        self.generation = self.generation.wrapping_add(1);
        self.seeking = true;
        self.send(PlaybackCommand::Seek(self.pos, self.generation))
    }
    pub fn pause(&mut self) {
        if !self.playing {
            return;
        }
        self.playing = false;
        self.send(PlaybackCommand::Pause)
    }
    fn toggle(&mut self) {
        if self.playing {
            self.pause()
        } else {
            self.playing = true;
            self.send(PlaybackCommand::Play)
        }
    }
    pub fn video(&self, p: &Pixels) -> El {
        let mut area = el()
            .w_full()
            .grow(1.)
            .center()
            .fill(C::srgb(SURFACE_DEEP))
            .pixels_fit(p, rune::SurfaceFit::Fit)
            .cursor(rune::Cursor::Pointer)
            .on_press(ShellView::toggle_play);
        if let Some(e) = &self.error {
            area = area.child(label(e).color(C::srgb(DANGER)))
        } else if self.opening {
            area = area.child(label("Loading video…").color(C::srgb(MUTED)))
        }
        area
    }
    pub fn back_button() -> El {
        Self::icon_button(Icon::ArrowBack, "Back").on_press(ShellView::close_media)
    }
    fn icon_button(icon: Icon, title: &str) -> El {
        widgets::tooltip(
            el().role("button")
                .cursor(rune::Cursor::Pointer)
                .size(28., 28.)
                .center()
                .radius(4.)
                .fill(C::srgb(CONTROL))
                .border(1., crate::theme::rgba(BORDER))
                .hover_border(crate::theme::rgba(0xFFFFFF2E))
                .hover_fill(C::srgb(CONTROL_HOVER))
                .child(icon.render(16., MUTED)),
            title,
        )
    }
    pub fn controls(&self) -> El {
        let (play, title) = if self.playing {
            (Icon::Pause, "Pause")
        } else {
            (Icon::Play, "Play")
        };
        let speaker = if self.muted || self.volume == 0. {
            Icon::VolumeOff
        } else if self.volume < 0.5 {
            Icon::VolumeDown
        } else {
            Icon::VolumeUp
        };
        let mut volume =
            el().size(28., 28.)
                .on_hover_change(|s: &mut ShellView, on, _| {
                    if let Some(v) = s.media() {
                        v.popover = on;
                    }
                })
                .child(
                    Self::icon_button(speaker, if self.muted { "Unmute" } else { "Mute" })
                        .on_press(|s: &mut ShellView| {
                            s.change_audio(None, true);
                            if let Some(v) = s.media() {
                                v.popover = true;
                            }
                        }),
                );
        if self.popover {
            let y = 8. + 88. * (1. - self.volume);
            volume = volume.child(
                el().absolute(-3., -118.)
                    .size(34., 118.)
                    .radius(RADIUS)
                    .fill(C::srgb(POPOVER))
                    .border(1., wash(BORDER))
                    .child(el().absolute(15., 15.).size(4., 88.).fill(C::srgb(CONTROL)))
                    .child(
                        el().absolute(15., y + 7.)
                            .size(4., 96. - y)
                            .fill(C::srgb(ACCENT)),
                    )
                    .child(
                        el().absolute(10., y)
                            .size(14., 14.)
                            .radius(7.)
                            .fill(C::srgb(ACCENT)),
                    )
                    .key("media-volume")
                    .cursor(rune::Cursor::Pointer)
                    .drag_threshold(0.)
                    .on_drag(|s: &mut ShellView, d, _| {
                        s.change_audio(
                            Some(((103. - d.y) / 88.).clamp(0., 1.)),
                            d.phase == rune::Phase::Up,
                        )
                    }),
            );
        }
        row()
            .center_y()
            .gap(4.)
            .child(Self::icon_button(play, title).on_press(ShellView::toggle_play))
            .child(volume)
    }
    pub fn view(&self, s: &ShellView, w: f32, h: f32) -> El {
        let c = s
            .clips
            .items
            .iter()
            .find(|c| c.path == self.clip.path)
            .unwrap_or(&self.clip);
        let width = 720f32.min(w);
        let height = (width * 9. / 16.).min((h - 122.).max(1.));
        let header = row()
            .w_full()
            .h(48.)
            .px(INSET)
            .gap(GAP)
            .center_y()
            .child(Self::back_button())
            .child(
                col()
                    .grow(1.)
                    .child(label(&c.display_name).truncate_fade())
                    .child(
                        label({
                            let mut info = if c.size_bytes > 0 {
                                format!("{:.1} MB", c.size_bytes as f64 / 1048576.)
                            } else {
                                c.path.clone()
                            };
                            if let Some(h) = c.height.filter(|h| *h > 0) {
                                info.push_str(&format!(" · {}p", if h == 1088 { 1080 } else { h }));
                            }
                            if let Some(date) = crate::clips_view::short_date(&c.stem) {
                                info.push_str(" · ");
                                info.push_str(&date);
                            }
                            info
                        })
                        .truncate()
                        .color(C::srgb(MUTED)),
                    ),
            )
            .child(
                s.action_button(c, Icon::Share, s.share_spec(c).0, true)
                    .fill(C::srgb(CONTROL))
                    .border(1., crate::theme::rgba(BORDER))
                    .disabled(c.uploading),
            );
        let mut footer = row()
            .w_full()
            .h(52.)
            .px(INSET)
            .gap(6.)
            .center_y()
            .child(self.controls())
            .child(label(format!(
                "{} / {}",
                clock(self.pos),
                clock(self.duration)
            )))
            .child(el().grow(1.));
        for (icon, name) in [
            (Icon::Cut, "Trim"),
            (Icon::FolderOpen, "Show in Explorer"),
            (Icon::Edit, "Rename"),
            (Icon::Delete, "Delete"),
        ] {
            let action = s.action_button(c, icon, name, false);
            footer = footer.child(match icon {
                Icon::Cut => action
                    .fill(C::srgb(CONTROL))
                    .border(1., crate::theme::rgba(BORDER)),
                Icon::Delete => action.hover_fill(crate::theme::rgba(DANGER_HOVER)),
                _ => action,
            });
        }
        let card = col()
            .size(width, height + 122.)
            .radius(RADIUS)
            .fill(C::srgb(SURFACE))
            .on_press(|_: &mut ShellView| {})
            .child(header)
            .child(self.video(&self.pixels).h(height))
            .child(row().w_full().center().child(widgets::slider(
                (width - 2. * INSET).max(14.),
                self.pos as f32 / self.duration.max(1) as f32,
                |s: &mut ShellView, x| {
                    if let Some(v) = &mut s.player {
                        v.seek((x * v.duration as f32) as u64)
                    }
                },
            )))
            .child(footer);
        col()
            .center()
            .fill(wash(OVERLAY))
            .on_press(ShellView::close_media)
            .child(card)
    }
}
pub fn wash(c: u32) -> C {
    C::srgb(c >> 8).alpha((c & 255) as f32 / 255.)
}
pub fn clock(t: u64) -> String {
    format!("{:02}:{:02}", t / 60000, t / 1000 % 60)
}
impl ShellView {
    pub fn close_media(&mut self) {
        self.player = None;
        if !self.trimmer.as_ref().is_some_and(|t| t.busy()) {
            self.trimmer = None
        }
    }
    pub fn open_player(&mut self, c: ClipEntry) {
        self.player = Some(PlayerView::new(self, c, false))
    }
    pub fn open_trim(&mut self, c: ClipEntry) {
        // The static renderer already has the opening frame at editor resolution.
        // Live playback owns a worker with a different output destination.
        let poster = self.player.take().filter(|v| {
            self.handle.is_none() && v.clip.path == c.path && v.pos == 0 && v.error.is_none()
        });
        let player = poster.unwrap_or_else(|| PlayerView::new(self, c, true));
        self.trimmer = Some(TrimmerView::new(self, player))
    }
    fn media(&mut self) -> Option<&mut PlayerView> {
        self.player
            .as_mut()
            .or_else(|| self.trimmer.as_mut().map(|t| &mut t.player))
    }
    fn toggle_play(&mut self) {
        if let Some(v) = self.media() {
            if !v.stop.load(Ordering::Relaxed) {
                v.toggle()
            }
        }
    }
    fn change_audio(&mut self, volume: Option<f32>, persist: bool) {
        let Some(v) = self.media() else { return };
        if let Some(x) = volume {
            v.volume = x;
            v.muted = x == 0.
        } else {
            v.muted = !v.muted;
            if !v.muted && v.volume == 0. {
                v.volume = 1.
            }
        }
        v.audio();
        if !persist {
            return;
        }
        let (x, m) = (v.volume, v.muted);
        if let Some(core) = &self.core {
            core.set_player_audio(x, m)
        }
    }
    pub fn media_key(&mut self, k: &Key) -> bool {
        if self.trimmer.as_ref().is_some_and(|t| t.busy()) {
            return true;
        }
        match k {
            Key::Escape => self.close_media(),
            Key::Text(x) if x == " " => self.toggle_play(),
            Key::Text(x) if x.eq_ignore_ascii_case("m") => self.change_audio(None, true),
            Key::Left | Key::Right if self.player.is_some() => {
                let v = self.player.as_mut().unwrap();
                v.seek(if *k == Key::Left {
                    v.pos.saturating_sub(5000)
                } else {
                    v.pos + 5000
                })
            }
            _ => return self.trimmer.as_mut().is_some_and(|t| t.key(k)),
        }
        true
    }
}
