# Design Principles — `clip`

> **ui-sdk Note:** Before using `ui-sdk` (in `tauri/ui/`), follow the `ui-sdk` skill if it's installed, and read `tauri/ui/node_modules/@ui-sdk/web/docs/llms.txt` (`node_modules/@ui-sdk/web/docs/llms.txt`). To build a new component, also search `node_modules/@ui-sdk/web/docs/core.md` by heading, and read `rendering.md` next to it.

This file defines the UI/UX and visual design principles for `clip` across its Tauri desktop app (`tauri/ui/`), native Windows UI helpers (`src/ui_kit/`, `tauri/src/main.rs`), and public share page (`worker/src/index.js`).

---

## 1. Visual Language & Palette

### Desktop App (`tauri/ui/src/style.css`)
- **Monochrome dark-neutral system**: Keep the desktop app calm, utilitarian, and distraction-free. Do not introduce saturated brand accents into settings or gallery chrome.
- **Core tokens** (`:root` in `tauri/ui/src/style.css`):
  - Canvas / window background: `#131314` (`--bg`)
  - Cards, bars, modals, toasts, context menus: `#1b1b1b` (`--surface`, `--glass-panel`, `--glass-bar`, `--glass-status`)
  - Interactive controls (buttons, keycaps, segmented options, selects): `#262628` (`--control`), hover `#303033` (`--control-hover`), ghost hover `#242426` (`--ghost-hover`), slider rail `#2E2E30` (`--rail-bg`)
  - Primary text & active accent: `#E3E3E3` (`--text`, `--accent`), hover `#F5F5F5` (`--accent-hover`). Active/selected surfaces invert text to `--bg` (`#131314`).
  - Secondary / muted text: `#9AA0A6` (`--muted`)
  - Danger / error / high-usage threshold: `#F28B82` (`--danger`), subtle hover `rgba(242, 139, 130, 0.14)` (`--danger-hover`), solid danger hover `#F6A59E`
  - Dividers & borders: `rgba(255, 255, 255, 0.08)` (`--border`), chrome bar hairlines `rgba(255, 255, 255, 0.06)`
- **Flat, crisp geometry**:
  - Use `--radius: 4px` on cards, buttons, inputs, modals, and toggle tracks (`3px` on inner toggle thumbs and scrollbar thumbs; `8px` on unmaximized `.app-shell`; `999px` only for the titlebar update pill).
  - Avoid drop-shadow clutter on inline cards and **never** use `backdrop-filter` on `.clip-card` (expensive in WebView2 during gallery scrolling).
- **State restraint**:
  - Active tabs (`.tab-btn.is-active`) and active segmented options (`.seg-btn.is-active`) must have **no hover color shift** so selected state stays unambiguous.
  - Reserve `--danger` strictly for destructive actions, errors, and high storage usage—never as decoration.

### Public Share Page (`worker/src/index.js`)
- Intentionally distinct from the monochrome desktop app: dark slate-teal (`#111B24` background, `#080E14` media well, `#45D6CC` primary CTA/links, `#F2F8FA` text, `#9CB6C5` metadata).
- Single centered `max-width: 960px` column, zero external assets/CDNs, responsive down to mobile widths.

---

## 2. Typography & Readability

- **Font stack**: Self-hosted `'Google Sans'` variable WOFF2 (`tauri/ui/public/fonts/`), falling back to `'Segoe UI', system-ui, -apple-system, sans-serif`. Never fetch fonts from external CDNs (blocked by CSP).
- **Type scale**:
  - `--fs-head: 17px` — modal titles
  - `--fs-title: 15px` — empty-state headings, keycaps
  - `--fs-md: 13.5px` — primary labels, body text, buttons, inputs
  - `--fs-sm: 12px` — hints, captions, clip metadata, status bar, toolbar
  - `--fs-cap: 11px` — clip duration badges
- **Numeric stability**: Always apply `font-variant-numeric: tabular-nums` on durations, bitrates, percentages, storage counters, version strings, and clip metadata so live updates never shift layout.
- **Text selection**: Keep `user-select: none` on app chrome and controls; explicitly allow `user-select: text` on text inputs so paths, URLs, and names can be copied/edited naturally.

---

## 3. Layout, Density & Window Behavior

- **Fixed-width, content-fitted frameless window**:
  - Window width is fixed at `880px` (`tauri/src/main.rs` sets the `880px` width, `resizable: false`, and `maximizable: false`; `tauri/tauri.conf.json` has `"windows": []`) with custom `46px` titlebar, `30px` contextual `#clips-toolbar` (Clips tab only), and `32px` `.status-bar`.
  - Height automatically fits the active view via `syncWindowHeight()` → `fit_window_height` (`tauri/src/main.rs`). Clips caps at `621px` (two rows of 3 cards) and hides its scrollbar (`.is-clips-tab`) so the scrollbar never overlaps cards.
  - Any UI addition that changes page height (new cards, conditional rows, expandable panels) must trigger `syncWindowHeight` and remain measurable by `measureTargetWindowHeight()`.
- **Pill-row & pill-grid architecture**:
  - Group related settings in `.glass-card` containers: `.pill-row` (`min-height: 44px`) for single-line settings, `.pill-stack` when a hint, error, or progress track sits below.
  - Full-width rows align controls using `--label-w: 156px`. Side-by-side pairs use `.pill-grid` (`gap: 6px`) with `.pill-label { width: auto }` so compact controls don't waste horizontal space.
  - Enforce `min-width: 0` on flexible text containers (`.pill-control`, `.path-text`, `.hint-text`, `.r2-storage-summary`) with `text-overflow: ellipsis`, and `flex-shrink: 0` on action buttons/keycaps so long paths or URLs never clip controls.
  - Multi-column cards (like `.audio-grid`) must pin bottom controls (`margin-top: auto`) so sliders align horizontally even when descriptions wrap.
- **Gallery performance**:
  - `.clips-grid` is 3 columns, `16:9` thumbnails on `#0D0D0E`.
  - Keep the first 6 cards (`.clip-card:nth-child(-n+6)`) eagerly laid out so initial window-height calculation is exact; `nth-child(n + 7)` uses `content-visibility: auto`.

---

## 4. Controls, Clarity & Copy

- **Right control for the job**:
  - 2–6 discrete choices → `.segmented` button group.
  - Continuous numeric setting → `.range-input` (with `--pct` track fill) + right-aligned `tabular-nums` readout.
  - On/off switch → `.toggle` (`40×22px`, or `.toggle-sm` `34×18px` in the status bar).
- **Make behavior obvious without hunting**:
  - Do not bury essential distinctions solely in hover `title` tooltips. Surface concise, plain-English explanations inline when behavior has non-obvious scope or rules (e.g., R2 auto-delete scope, audio source differences, mic boost above 100%).
  - Keep active device/routing state visible when a source is enabled so users can immediately verify what is being captured.
  - Use clear, direct copy free of jargon or filler. State concrete effects ("goes to the Windows Recycle Bin", "Local .mp4 files on this PC stay safe").
- **Safe destructive & background-app behavior**:
  - Closing the window (`X`) hides to the system tray while keeping background recording alive; quitting is explicit (`Quit clip` + confirmation modal).
  - Irreversible or high-impact actions (delete clips, clear R2, revoke invite, quit while recording) require a `.modal-card` confirmation dialog explaining the exact outcome.
- **Tactile restraint**:
  - Hover transitions are subtle 4–6 RGB shifts (`#262628` → `#303033`). Avoid bouncy click/scale animations in the desktop UI.

---

## 5. Motion, Accessibility & Security

- **Reduced motion**:
  - Native/window animations (`fit_window_height` via `DwmFlush`) must honor `clip::ui_kit::theme::reduced_motion()` (`SPI_GETCLIENTAREAANIMATION`), using `T_TOGGLE` (`0.15s`) and `ease_in_out` when enabled.
  - HTML/CSS prototypes and web views must honor `@media (prefers-reduced-motion: reduce)`.
- **Keyboard & ARIA**:
  - Preserve `role="tablist"` / `role="tab"` / `aria-selected`, `role="dialog"` / `aria-modal="true"`, `aria-live="polite"` on toasts, and `Esc` dismissal for modals, context menus, and hotkey capture.
- **Strict self-containment & secret hygiene**:
  - Desktop UI must obey `tauri.conf.json` CSP (`default-src 'self'`, no remote scripts, styles, or fonts).
  - Never send secrets (such as `share_key`) to the webview (`FrontendConfig` only exposes `has_share_key: bool`).

## 6. Post-Change Workflow

- **After finishing changes, close the app, rebuild, and reopen**: Stop any running `clip.exe`, run `npm --prefix tauri/ui run build` and `cargo build --release --workspace`, copy `target/release/clip.exe` to `../clip.exe`, and reopen `../clip.exe`.
