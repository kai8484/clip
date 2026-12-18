// ---- palette ------------------------------------------------------------------------------

pub const BG: u32 = 0x09090B;
pub const SURFACE: u32 = 0x131417;
pub const SURFACE_DEEP: u32 = 0x060608;
pub const CONTROL: u32 = 0x1B1D22;
pub const CONTROL_HOVER: u32 = 0x252830;
/// Dropdown/popover well that floats above a card.
pub const POPOVER: u32 = 0x101114;
pub const TEXT: u32 = 0xF4F4F6;
pub const MUTED: u32 = 0x8B8E96;
pub const ACCENT: u32 = 0xE4E4E7;
/// `ACCENT` under the cursor.
pub const ACCENT_HOVER: u32 = 0xF6F6F8;
pub const DANGER: u32 = 0xEF4444;
/// Text/icons on a `DANGER` fill.
pub const ON_DANGER: u32 = 0xFFFFFF;
/// `DANGER` under the cursor when it is used as a fill.
pub const DANGER_SOLID_HOVER: u32 = 0xF25A5A;
/// `--danger-hover`: the translucent red wash behind destructive ghost buttons.
pub const DANGER_HOVER: u32 = 0xEF444424;
pub const BORDER: u32 = 0xFFFFFF1A;
/// Border of a focused text input.
pub const FOCUS_BORDER: u32 = 0xE4E4E7AA;
pub const LIVE: u32 = 0x34D399;
pub const CLOSE_HOVER: u32 = 0xE81123;

/// Wash over the trimmed-out ends of the trimmer's timeline.
pub const TRACK_DIM: u32 = 0x09090BD0;

/// Modal scrim: 62% black, matching `--ui-overlay`.
pub const OVERLAY: u32 = 0x0000009E;
/// Text selection wash inside inputs.
pub const SELECTION: u32 = 0xE4E4E733;

// ---- type scale ---------------------------------------------------------------------------

pub const FS_TITLE: f32 = 15.0;
pub const FS_MD: f32 = 13.5;
pub const FS_SM: f32 = 12.0;
pub const FS_CAP: f32 = 11.0;

// ---- metrics ------------------------------------------------------------------------------

pub const RADIUS: f32 = 4.0;
pub const TITLEBAR_HEIGHT: f32 = 40.0;
pub const TOOLBAR_HEIGHT: f32 = 38.0;
pub const WINDOW_WIDTH: f32 = 880.0;
/// Startup height: the Clips page at its two-row gallery cap. Every page measures its own content
/// and the shell fits the window to it, so this is only what the first frame opens at.
pub const WINDOW_HEIGHT: f32 = 620.0;
/// Floor for a content-fitted window: `main.rs` also hands it to the platform as the window's
/// minimum track size, which is why the window can never shrink past it.
pub const WINDOW_MIN_HEIGHT: f32 = 240.0;

// ---- fonts --------------------------------------------------------------------------------

/// Shown when the bundled face cannot be registered.
pub const FALLBACK_FONT_FAMILY: &str = "Segoe UI";
/// Family name the bundled Google Sans variable font declares (`name` id 1/16).
///
/// The shipped face is the 18pt optical size of the variable font, which is part of the family
/// name DirectWrite resolves against: using "Google Sans" would silently miss the custom
/// collection and fall back to the system UI font.
pub const BUNDLED_FONT_FAMILY: &str = "Google Sans 18pt";

pub const GAP: f32 = 10.;
pub const INSET: f32 = 12.;
pub fn register_fonts<S>(spec: &mut rune::AppSpec<S>) {
    spec.fonts = &[include_bytes!(
        "../../assets/fonts/GoogleSans-Variable-latin.ttf"
    )];
    spec.families = (BUNDLED_FONT_FAMILY, "Consolas");
}

pub fn style(size: f32) -> rune::tok::TextStyle {
    rune::tok::TextStyle {
        size,
        ..rune::tok::type_::LABEL
    }
}

pub const PAGE_PAD: f32 = 16.;
pub const CARD_GAP: f32 = 6.;
pub fn rgba(value: u32) -> rune::Color {
    rune::Color::srgb(value >> 8).alpha((value & 255) as f32 / 255.)
}
pub fn weighted(size: f32, weight: f32) -> rune::tok::TextStyle {
    rune::tok::TextStyle {
        weight,
        ..style(size)
    }
}
