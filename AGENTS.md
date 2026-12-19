# Design Principles — `clip`

> **GPUI Note:** The desktop UI is native GPUI (`gpui/src/`), not a webview. Draw with `gpui` elements and the tokens in `gpui/src/theme.rs`; never hardcode colors, sizes or fonts in a view.

This file defines the UI/UX and visual design principles for `clip` across its GPUI desktop app (`gpui/src/`), shared native Windows helpers (`src/ui_kit/`), and public share page (`worker/src/index.js`).

---

## 1. Visual Language & Palette

### Desktop App (`gpui/src/theme.rs`, `gpui/src/shell.rs`)
- **Monochrome dark-neutral system**: Keep the desktop app calm, utilitarian, and distraction-free. Do not introduce saturated brand accents into settings or gallery chrome.
- **Core tokens** (`gpui/src/theme.rs`):
  - Canvas / window background: `0x09090B` (`BG`)
  - Cards, bars, modals, context menus: `0x131417` (`SURFACE`), page wells `0x060608` (`SURFACE_DEEP`)
  - Interactive controls (buttons, keycaps, segmented options, selects): `0x1B1D22` (`CONTROL`), hover `0x252830` (`CONTROL_HOVER`)
  - Primary text & active accent: `0xF4F4F6` (`TEXT`, `ACCENT`). Active/selected surfaces invert text to `BG`; `SELECTION` (`0xE4E4E733`) is the input selection wash.
  - Secondary / muted text: `0x8B8E96` (`MUTED`)
  - Danger / error / high-usage threshold: `0xEF4444` (`DANGER`), translucent hover `0xEF444424` (`DANGER_HOVER`)
  - Dividers & borders: `BORDER` = 10% white (`0xFFFFFF1A`); `CLOSE_HOVER` (`0xE81123`) is the titlebar close button only.
- **Flat, crisp geometry**:
  - Use `RADIUS` (`4px`) on cards, buttons, inputs, modals, and toggle tracks.
  - Avoid drop-shadow clutter on inline cards and **never** blur backgrounds behind `clip` cards (an offscreen surface per card during gallery scrolling is expensive).
- **State restraint**:
  - Active tabs and active segmented options must have **no hover color shift** so selected state stays unambiguous.
  - Reserve `DANGER` strictly for destructive actions, errors, and high storage usage—never as decoration.

### Public Share Page (`worker/src/index.js`)
- Intentionally distinct from the monochrome desktop app: dark slate-teal (`#111B24` background, `#080E14` media well, `#45D6CC` primary CTA/links, `#F2F8FA` text, `#9CB6C5` metadata).
- Single centered `max-width: 960px` column, zero external assets/CDNs, responsive down to mobile widths.

---

## 2. Typography & Readability

- **Font stack**: Self-hosted `'Google Sans'` variable WOFF2 (`assets/fonts/GoogleSans-Variable-latin.woff2`), registered at startup by `theme::register_fonts`, falling back to `FALLBACK_FONT_FAMILY` (`'Segoe UI'`). Always read the family from `theme::font_family()`; never fetch fonts from external sources.
- **Type scale** (`gpui/src/theme.rs`):
  - `FS_TITLE: 15.0` — empty-state headings, modal titles, keycaps
  - `FS_MD: 13.5` — primary labels, body text, buttons, inputs
  - `FS_SM: 12.0` — hints, captions, clip metadata, status bar, toolbar
  - `FS_CAP: 11.0` — clip duration badges
- **Numeric stability**: Durations, bitrates, percentages, storage counters, version strings, and clip metadata must not shift layout as they update; keep them in fixed-width cells or a monospace family.
- **Text selection**: App chrome and controls are not text-selectable; text inputs are, so paths, URLs, and names can be copied/edited naturally.

---

## 3. Layout, Density & Window Behavior

- **Fixed-width, content-fitted frameless window**:
  - Window width is fixed at `880px` (`WINDOW_WIDTH`; `window_options` in `gpui/src/main.rs` sets `is_resizable: false`) with a custom `TITLEBAR_HEIGHT` (`40px`) titlebar, a `TOOLBAR_HEIGHT` (`38px`) contextual clips toolbar (`clips_toolbar` in `shell.rs`, Clips tab only), and a `32px` status bar.
  - Height follows the active view; Clips caps at the two-row gallery height and hides its scrollbar so the scrollbar never overlaps cards.
  - Any UI addition that changes page height (new cards, conditional rows, expandable panels) must keep the measured height in step with what is rendered.
- **Row & card architecture**:
  - Group related settings in surface cards: single-line rows (`min-height: 44px`) for one setting, stacked rows when a hint, error, or progress track sits below.
  - Full-width rows align controls with a fixed label width (`156px`). Side-by-side pairs use a compact grid so controls don't waste horizontal space.
  - Flexible text containers must shrink and ellipsize (paths, URLs, hints); action buttons and keycaps never shrink.
  - Multi-column cards (like the audio grid) pin bottom controls so sliders align across columns even when descriptions wrap.

---

## 4. Controls, Clarity & Copy

- **Right control for the job**:
  - 2–6 discrete choices → segmented button group.
  - Continuous numeric setting → slider with track fill + right-aligned tabular readout.
  - On/off switch → toggle (`40×22px`, or the `34×18px` small variant in the status bar).
- **Make behavior obvious without hunting**:
  - Do not bury essential distinctions solely in hover tooltips. Surface concise, plain-English explanations inline when behavior has non-obvious scope or rules (e.g., R2 auto-delete scope, audio source differences, mic boost above 100%).
  - Keep active device/routing state visible when a source is enabled so users can immediately verify what is being captured.
  - Use clear, direct copy free of jargon or filler. State concrete effects ("goes to the Windows Recycle Bin", "Local .mp4 files on this PC stay safe").
- **Safe destructive & background-app behavior**:
  - Closing the window (`X`) hides to the system tray while keeping background recording alive; quitting is explicit (`Quit clip` + confirmation modal).
  - Irreversible or high-impact actions (delete clips, clear R2, revoke invite, quit while recording) require a confirmation dialog (`gpui/src/modals.rs`) explaining the exact outcome.
- **Tactile restraint**:
  - Hover transitions are subtle 4–6 RGB shifts (`CONTROL` → `CONTROL_HOVER`). Avoid bouncy click/scale animations in the desktop UI.

---

## 5. Motion, Accessibility & Security

- **Reduced motion**:
  - Any animation must honor `clip::ui_kit::theme::reduced_motion()` (`SPI_GETCLIENTAREAANIMATION`) and shorten to no transition when it is disabled.
  - HTML/CSS prototypes and the web view must honor `@media (prefers-reduced-motion: reduce)`.
- **Keyboard & accessibility**:
  - Preserve keyboard access to tabs, dialogs and hotkey capture: `Tab`/arrow navigation within a group, `Esc` dismissal for modals, context menus, and hotkey capture.
  - Announce transient status (recorded/uploaded state) in the status bar rather than relying on color alone.
- **Strict self-containment & secret hygiene**:
  - The desktop UI ships no remote scripts, styles, or fonts; everything it renders is local and compiled in.
  - Never surface secrets (such as `share_key`) in the UI (`FrontendConfig` only exposes `has_share_key: bool`).

## 6. Agent Workflow & Gotchas

### Process & Binary
- After each app task or change, close any running `clip.exe`, run `cargo +1.99.1 build --release -p clip-rune` from `Z:\other shit\Downloads\clip\src`, then copy `target\release\clip-rune.exe` to `Z:\other shit\Downloads\clip\clip.exe` so the updated app is ready to view.
- For GPUI-only local iteration, use `cargo build --profile fast -p clip-gpui` (outputs `target/fast/clip.exe` — skips thin LTO and uses incremental builds for ~3–5s rebuilds). Reserve `--release` (`target/release/clip.exe`) for final shipping builds.
- Always stop the running process before building or launching (a stale process blocks single-instance startup and locks the binary):
  ```powershell
  Stop-Process -Name clip -Force -ErrorAction SilentlyContinue
  ```
- Then copy `target/fast/clip.exe` (or `target/release/clip.exe` for shipping) to `../clip.exe`.

### Live Screenshots (Locked Desktop / Mobile)
- `CopyFromScreen` fails with `The handle is invalid` when the desktop is locked.
- `Process.MainWindowHandle` returns the hidden tray window (`0x0`), not the visible app window.
- Instead, enumerate visible top-level windows for the PID via `EnumWindows` + `IsWindowVisible` + `GetWindowThreadProcessId` (keep width > 200), then capture with `PrintWindow(hwnd, hdc, 2)` (`PW_RENDERFULLCONTENT`).

### Local Data & Clips
- Config lives at `../data/config.json` (not `%APPDATA%`).
- App clips live in `../clips/clip_*.mp4`.
- Avoid `C:\Users\<user>\Videos`: it contains HEVC clips that fail without an HEVC decoder.

### Cloudflare Worker (`worker/`)
- Upload endpoint is `PUT /upload/{slug}.mp4` (not `PUT /{slug}.mp4`).
- Cloudflare Cache API ignores `Vary: User-Agent`.
- Discordbot `GET /{slug}` redirects `302` to `/{slug}.mp4` for a bare title-less video player.
- Test with `node --test src/index.test.mjs`; deploy with `npx wrangler deploy`.

### Tests & Parallel Agents
- Do **not** run `cargo build` / `cargo test` concurrently across parallel agents.
- `src/record/recorder.rs` already defines `#[global_allocator]` under `#[cfg(test)]`; never define a second `#[global_allocator]` in other test modules.
