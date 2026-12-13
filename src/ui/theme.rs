//! Forge's look: one set of tokens (colors, type, spacing, shadows, motion) and the hand-drawn widgets every page
//! shares, so the app reads as one calm, consistent thing. Depth comes from surface tone and soft shadows, not lines;
//! orange means "do this", green "it's running", red "needs you", violet "an agent does this".
//!
//! Motion: things move when they change and stop when nothing does. Time-driven effects go through
//! [`motion::progress`], which keeps frames coming only while the effect runs; loops (spinners, shimmer) only while
//! something is in progress, at most 30 fps, never while the window is in the background. "Calm motion" turns movement
//! into the final state.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Id, Mesh, Painter, Pos2, Rect, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, Vec2, epaint::PathShape, epaint::Shadow, pos2, text::LayoutJob, vec2,
};
use std::f32::consts::TAU;
use std::cell::{Cell, RefCell};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

// tokens ----------------------------------------------------------------------------------------------------------------

/// `#RRGGBB`.
const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// `rgba(r, g, b, alpha)` (unmultiplied, like CSS).
const fn a(r: u8, g: u8, b: u8, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied_const(r, g, b, (alpha * 255.0 + 0.5) as u8)
}

/// `c` at `alpha` (0..1), unmultiplied.
/// A QR code is dark on light in every theme (cameras read it best that way).
pub const QR_LIGHT: Color32 = Color32::WHITE;
pub const QR_DARK: Color32 = Color32::BLACK;

pub fn alpha(c: Color32, alpha: f32) -> Color32 {
    let [r, g, b, _] = c.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// A raised surface's shadow: a soft key light and a tight ambient one (light themes need both to read as lifted).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Elev {
    pub key: Shadow,
    pub ambient: Shadow,
}

impl Elev {
    pub const NONE: Elev = Elev { key: Shadow::NONE, ambient: Shadow::NONE };
    pub fn lerp(&self, o: &Elev, t: f32) -> Elev {
        Elev { key: lerp_shadow(&self.key, &o.key, t), ambient: lerp_shadow(&self.ambient, &o.ambient, t) }
    }
}

impl From<Shadow> for Elev {
    fn from(key: Shadow) -> Elev {
        Elev { key, ambient: Shadow::NONE }
    }
}

fn lerp_shadow(a: &Shadow, b: &Shadow, t: f32) -> Shadow {
    let n = |x: f32, y: f32| x + (y - x) * t;
    Shadow {
        offset: [n(a.offset[0] as f32, b.offset[0] as f32).round() as i8, n(a.offset[1] as f32, b.offset[1] as f32).round() as i8],
        blur: n(a.blur as f32, b.blur as f32).round() as u8,
        spread: n(a.spread as f32, b.spread as f32).round() as u8,
        color: mix(a.color, b.color, t),
    }
}

trait Blend: Copy {
    fn blend(&self, o: &Self, t: f32) -> Self;
}
impl Blend for Color32 {
    fn blend(&self, o: &Self, t: f32) -> Self {
        mix(*self, *o, t)
    }
}
impl Blend for Elev {
    fn blend(&self, o: &Self, t: f32) -> Self {
        self.lerp(o, t)
    }
}
impl Blend for f32 {
    fn blend(&self, o: &Self, t: f32) -> Self {
        self + (o - self) * t
    }
}
impl Blend for [Color32; 6] {
    fn blend(&self, o: &Self, t: f32) -> Self {
        std::array::from_fn(|k| mix(self[k], o[k], t))
    }
}

/// Lists the token fields once: the struct, its crossfade (`lerp`) and the field count come from it, so a new token
/// can't be left out of the fade.
macro_rules! tokens {
    ($($(#[$m:meta])* $name:ident : $ty:ty),* $(,)?) => {
        /// Every color, shadow and fill alpha of one theme + accent. Read through [`tok`] (the blend on screen).
        #[derive(Clone, Copy, Debug, PartialEq)]
        pub struct Tokens { $($(#[$m])* pub $name: $ty,)* }
        impl Tokens {
            #[cfg(test)]
            pub const FIELDS: usize = [$(stringify!($name)),*].len();
            /// `self` at t = 0, `o` at t = 1.
            pub fn lerp(&self, o: &Tokens, t: f32) -> Tokens {
                Tokens { $($name: Blend::blend(&self.$name, &o.$name, t),)* }
            }
        }
    };
}

tokens! {
    bg: Color32,
    sidebar: Color32,
    surface1: Color32,
    surface2: Color32,
    surface3: Color32,
    /// Segmented thumb, raised chip.
    thumb: Color32,
    /// The active sidebar row.
    nav_on: Color32,
    hairline: Color32,
    hairline_strong: Color32,
    /// 1 px lit edge on raised surfaces (modals, menus, toasts, palette).
    edge: Color32,
    /// Card outline (none on dark, a hairline on light).
    card_edge: Color32,
    /// Hover overlay (white on dark, ink on light).
    hover: Color32,
    press: Color32,
    /// Keyboard focus ring.
    focus: Color32,
    text1: Color32,
    text2: Color32,
    text3: Color32,
    accent: Color32,
    accent_hover: Color32,
    accent_press: Color32,
    accent_soft: Color32,
    /// Accent-colored text (links, ports): passes 4.5:1 where `accent` would not.
    accent_text: Color32,
    on_accent: Color32,
    ok: Color32,
    ok_soft: Color32,
    warn: Color32,
    warn_soft: Color32,
    bad: Color32,
    bad_soft: Color32,
    info: Color32,
    info_soft: Color32,
    violet: Color32,
    violet_soft: Color32,
    /// Text on solid green / red / violet fills.
    on_ok: Color32,
    on_bad: Color32,
    on_violet: Color32,
    /// Code boxes and log panes.
    code_bg: Color32,
    /// Modal and palette backdrop: a wash toward the theme's own background.
    frost: Color32,
    /// Old name of `frost`.
    scrim: Color32,
    selection: Color32,
    /// Skeleton sweep band.
    shimmer: Color32,
    /// Progress-bar sheen.
    sheen: Color32,
    knob: Color32,
    knob_shadow: Color32,
    kbd_shadow: Color32,
    /// Welcome backdrop lights.
    glow1: Color32,
    glow2: Color32,
    /// Service colors in Logs.
    series: [Color32; 6],
    e1: Elev,
    e2: Elev,
    e3: Elev,
    /// The alpha every `*_soft` fill uses.
    soft_alpha: f32,
    /// 1 on dark themes, 0 on light ones (blends during a switch): which way `lift` goes.
    darkness: f32,
}

/// A theme you can pick.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ThemeId {
    Dark,
    Light,
    Midnight,
    Dim,
    Sand,
    Contrast,
}

/// System follows the computer; Fixed is one theme.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Choice {
    System,
    Fixed(ThemeId),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Accent {
    Ember,
    Ocean,
    Lagoon,
    Orchid,
    Graphite,
}

/// Which column of the accent table a theme uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    Dark,
    Light,
    Contrast,
}

pub fn family(t: ThemeId) -> Family {
    match t {
        ThemeId::Dark | ThemeId::Midnight | ThemeId::Dim => Family::Dark,
        ThemeId::Light | ThemeId::Sand => Family::Light,
        ThemeId::Contrast => Family::Contrast,
    }
}

impl ThemeId {
    pub const ALL: [ThemeId; 6] = [ThemeId::Dark, ThemeId::Light, ThemeId::Midnight, ThemeId::Dim, ThemeId::Sand, ThemeId::Contrast];
    /// The themes Settings and the palette offer.
    pub const SHOWN: [ThemeId; 6] = Self::ALL;
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "dark" => ThemeId::Dark,
            "light" => ThemeId::Light,
            "midnight" | "black" | "oled" => ThemeId::Midnight,
            "dim" => ThemeId::Dim,
            "sand" => ThemeId::Sand,
            "contrast" | "high-contrast" | "hc" => ThemeId::Contrast,
            _ => return None,
        })
    }
    pub fn key(self) -> &'static str {
        match self {
            ThemeId::Dark => "dark",
            ThemeId::Light => "light",
            ThemeId::Midnight => "midnight",
            ThemeId::Dim => "dim",
            ThemeId::Sand => "sand",
            ThemeId::Contrast => "contrast",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ThemeId::Dark => "Dark",
            ThemeId::Light => "Light",
            ThemeId::Midnight => "Midnight",
            ThemeId::Dim => "Dim",
            ThemeId::Sand => "Sand",
            ThemeId::Contrast => "High contrast",
        }
    }
    pub fn blurb(self) -> &'static str {
        match self {
            ThemeId::Dark => "Dark",
            ThemeId::Light => "Light",
            ThemeId::Midnight => "True black, for OLED screens",
            ThemeId::Dim => "Softer dark grey",
            ThemeId::Sand => "Warm and easy on the eyes",
            ThemeId::Contrast => "Strongest text and outlines",
        }
    }
    pub fn is_light(self) -> bool {
        family(self) == Family::Light
    }
}

impl Choice {
    pub fn parse(s: &str) -> Option<Self> {
        if s.trim().eq_ignore_ascii_case("system") { Some(Choice::System) } else { ThemeId::parse(s).map(Choice::Fixed) }
    }
    pub fn key(self) -> &'static str {
        match self {
            Choice::System => "system",
            Choice::Fixed(t) => t.key(),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Choice::System => "System",
            Choice::Fixed(t) => t.label(),
        }
    }
}

impl Accent {
    pub const ALL: [Accent; 5] = [Accent::Ember, Accent::Ocean, Accent::Lagoon, Accent::Orchid, Accent::Graphite];
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "ember" | "orange" => Accent::Ember,
            "ocean" | "blue" => Accent::Ocean,
            "lagoon" | "teal" => Accent::Lagoon,
            "orchid" | "pink" | "magenta" => Accent::Orchid,
            "graphite" | "grey" | "gray" | "none" => Accent::Graphite,
            _ => return None,
        })
    }
    pub fn key(self) -> &'static str {
        match self {
            Accent::Ember => "ember",
            Accent::Ocean => "ocean",
            Accent::Lagoon => "lagoon",
            Accent::Orchid => "orchid",
            Accent::Graphite => "graphite",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Accent::Ember => "Ember",
            Accent::Ocean => "Ocean",
            Accent::Lagoon => "Lagoon",
            Accent::Orchid => "Orchid",
            Accent::Graphite => "Graphite",
        }
    }
    /// accent, hover, press, text, on-accent for a family.
    fn values(self, f: Family) -> [Color32; 5] {
        use Accent::*;
        use Family as F;
        let v = match (self, f) {
            (Ember, F::Dark) => [0xFF8A4C, 0xFFA06B, 0xF2763A, 0xFFB48A, 0x1C0F07],
            (Ember, F::Light) => [0xF0682A, 0xF57E45, 0xDA5A1F, 0xB5470F, 0x1C0F07],
            (Ember, F::Contrast) => [0xFFA066, 0xFFB585, 0xFF8A4C, 0xFFC29E, 0x1C0F07],
            (Ocean, F::Dark) => [0x5B9BFF, 0x7AAEFF, 0x4A88F0, 0x9CC2FF, 0x06142B],
            (Ocean, F::Light) => [0x2563EB, 0x1F5AD8, 0x1A4DBF, 0x1F55CC, 0xFFFFFF],
            (Ocean, F::Contrast) => [0x7FB0FF, 0x9CC2FF, 0x5B9BFF, 0xB5D0FF, 0x06142B],
            (Lagoon, F::Dark) => [0x2CC5D6, 0x4DD3E2, 0x1FAFBF, 0x7FE0EA, 0x03181B],
            (Lagoon, F::Light) => [0x0B7A86, 0x0A6F7A, 0x08616B, 0x096C77, 0xFFFFFF],
            (Lagoon, F::Contrast) => [0x4ADCEB, 0x7FE6F0, 0x2CC5D6, 0x9AEDF4, 0x03181B],
            (Orchid, F::Dark) => [0xE46BD0, 0xEC88DB, 0xD457BE, 0xF2A6E5, 0x25061F],
            (Orchid, F::Light) => [0xB0369B, 0xA0308D, 0x8C2A7C, 0xA12F8E, 0xFFFFFF],
            (Orchid, F::Contrast) => [0xF08ADD, 0xF5A7E8, 0xE46BD0, 0xF8BFEE, 0x25061F],
            (Graphite, F::Dark) => [0xE4E6EB, 0xFFFFFF, 0xC9CCD3, 0xE4E6EB, 0x111216],
            (Graphite, F::Light) => [0x2A2D34, 0x3A3E47, 0x1C1E23, 0x2A2D34, 0xFFFFFF],
            (Graphite, F::Contrast) => [0xFFFFFF, 0xFFFFFF, 0xDADADF, 0xFFFFFF, 0x000000],
        };
        v.map(hex)
    }
    /// The swatch color in a theme of family `f`.
    pub fn swatch(self, f: Family) -> Color32 {
        self.values(if f == Family::Light { Family::Light } else { Family::Dark })[0]
    }
}

/// The parts of a theme that don't depend on the accent.
struct Base {
    bg: u32,
    sidebar: u32,
    s1: u32,
    s2: u32,
    s3: u32,
    thumb: u32,
    nav_on: u32,
    /// (r, g, b) of the line/overlay ink, and alphas of hairline, strong, edge, card edge, hover, press.
    ink: (u8, u8, u8),
    lines: [f32; 6],
    text: [u32; 3],
    /// ok, warn, bad, info, violet.
    status: [u32; 5],
    soft: f32,
    on_dark: bool,
    code_bg: u32,
    frost: Color32,
    shimmer: Color32,
    sheen: Color32,
    knob: Color32,
    knob_shadow: Color32,
    kbd_shadow: Color32,
    glow: [f32; 2],
    light_series: bool,
}

const WHITE_INK: (u8, u8, u8) = (255, 255, 255);
const NAVY_INK: (u8, u8, u8) = (16, 24, 40);
const WARM_INK: (u8, u8, u8) = (60, 42, 12);

fn base(t: ThemeId) -> Base {
    match t {
        ThemeId::Dark => Base {
            bg: 0x0B0C0F,
            sidebar: 0x0F1014,
            s1: 0x14161B,
            s2: 0x1A1D24,
            s3: 0x222630,
            thumb: 0x2A2E38,
            nav_on: 0x222630,
            ink: WHITE_INK,
            lines: [0.06, 0.11, 0.04, 0.0, 0.05, 0.09],
            text: [0xEDEEF2, 0xA1A6B3, 0x8A90A0],
            status: [0x3DD68C, 0xF5B544, 0xF2555A, 0x6B97FF, 0xA486FF],
            soft: 0.14,
            on_dark: true,
            code_bg: 0x08090C,
            frost: a(5, 6, 8, 0.62),
            shimmer: a(255, 255, 255, 0.05),
            sheen: a(255, 255, 255, 0.16),
            knob: hex(0xFFFFFF),
            knob_shadow: a(0, 0, 0, 0.20),
            kbd_shadow: a(0, 0, 0, 0.40),
            glow: [0.08, 0.05],
            light_series: false,
        },
        ThemeId::Light => Base {
            bg: 0xF6F6F7,
            sidebar: 0xEFEFF1,
            s1: 0xFFFFFF,
            s2: 0xFFFFFF,
            s3: 0xECEDF0,
            thumb: 0xFFFFFF,
            nav_on: 0xFFFFFF,
            ink: NAVY_INK,
            lines: [0.08, 0.14, 0.06, 0.08, 0.045, 0.08],
            text: [0x16181D, 0x535866, 0x646978],
            status: [0x0A7A4A, 0x8A5A00, 0xC42F36, 0x2A5FD6, 0x6544D4],
            soft: 0.10,
            on_dark: false,
            code_bg: 0xF1F2F4,
            frost: a(236, 237, 241, 0.74),
            shimmer: a(255, 255, 255, 0.65),
            sheen: a(255, 255, 255, 0.35),
            knob: hex(0xFFFFFF),
            knob_shadow: a(16, 24, 40, 0.18),
            kbd_shadow: a(16, 24, 40, 0.14),
            glow: [0.10, 0.07],
            light_series: true,
        },
        ThemeId::Midnight => Base {
            bg: 0x000000,
            sidebar: 0x050506,
            s1: 0x0C0D10,
            s2: 0x131519,
            s3: 0x1C1F25,
            thumb: 0x262A32,
            nav_on: 0x1C1F25,
            ink: WHITE_INK,
            lines: [0.07, 0.13, 0.08, 0.05, 0.055, 0.10],
            text: [0xEDEEF2, 0xA1A6B3, 0x868C9B],
            status: [0x3DD68C, 0xF5B544, 0xF2555A, 0x6B97FF, 0xA486FF],
            soft: 0.16,
            on_dark: true,
            code_bg: 0x050507,
            frost: a(0, 0, 0, 0.72),
            shimmer: a(255, 255, 255, 0.05),
            sheen: a(255, 255, 255, 0.18),
            knob: hex(0xFFFFFF),
            knob_shadow: a(0, 0, 0, 0.30),
            kbd_shadow: a(255, 255, 255, 0.08),
            glow: [0.07, 0.04],
            light_series: false,
        },
        ThemeId::Dim => Base {
            bg: 0x1D1F24,
            sidebar: 0x1A1C20,
            s1: 0x24272D,
            s2: 0x2B2E35,
            s3: 0x343840,
            thumb: 0x3D424B,
            nav_on: 0x343840,
            ink: WHITE_INK,
            lines: [0.07, 0.12, 0.05, 0.0, 0.05, 0.09],
            text: [0xE4E6EB, 0xB0B5C0, 0xA0A6B2],
            status: [0x4CD494, 0xEDB75A, 0xF6878A, 0x7FA5FF, 0xB09AFF],
            soft: 0.16,
            on_dark: true,
            code_bg: 0x17191D,
            frost: a(16, 17, 20, 0.62),
            shimmer: a(255, 255, 255, 0.06),
            sheen: a(255, 255, 255, 0.16),
            knob: hex(0xFFFFFF),
            knob_shadow: a(0, 0, 0, 0.20),
            kbd_shadow: a(0, 0, 0, 0.35),
            glow: [0.07, 0.05],
            light_series: false,
        },
        ThemeId::Sand => Base {
            bg: 0xF4F0E8,
            sidebar: 0xECE6DA,
            s1: 0xFCFAF6,
            s2: 0xFFFDFA,
            s3: 0xE7E0D2,
            thumb: 0xFFFDFA,
            nav_on: 0xFCFAF6,
            ink: WARM_INK,
            lines: [0.10, 0.16, 0.07, 0.08, 0.05, 0.09],
            text: [0x24211C, 0x574F44, 0x685F52],
            status: [0x2A7238, 0x865600, 0xB8352E, 0x2C5DB8, 0x6544C8],
            soft: 0.12,
            on_dark: false,
            code_bg: 0xEFE9DE,
            frost: a(236, 230, 218, 0.76),
            shimmer: a(255, 253, 250, 0.70),
            sheen: a(255, 255, 255, 0.35),
            knob: hex(0xFFFDFA),
            knob_shadow: a(60, 42, 12, 0.18),
            kbd_shadow: a(60, 42, 12, 0.16),
            glow: [0.10, 0.10],
            light_series: true,
        },
        ThemeId::Contrast => Base {
            bg: 0x000000,
            sidebar: 0x000000,
            s1: 0x0B0B0C,
            s2: 0x121214,
            s3: 0x1E1E21,
            thumb: 0x2C2C30,
            nav_on: 0x1E1E21,
            ink: WHITE_INK,
            lines: [0.28, 0.45, 0.35, 0.28, 0.10, 0.16],
            text: [0xFFFFFF, 0xE2E2E6, 0xC2C2C8],
            status: [0x5BEBA4, 0xFFCB57, 0xFF7A7E, 0x8DB2FF, 0xC2AEFF],
            soft: 0.22,
            on_dark: true,
            code_bg: 0x000000,
            frost: a(0, 0, 0, 0.82),
            shimmer: a(255, 255, 255, 0.12),
            sheen: a(255, 255, 255, 0.30),
            knob: hex(0xFFFFFF),
            knob_shadow: Color32::TRANSPARENT,
            kbd_shadow: a(255, 255, 255, 0.35),
            glow: [0.0, 0.0],
            light_series: false,
        },
    }
}

fn sh(y: i8, blur: u8, ink: (u8, u8, u8), al: f32) -> Shadow {
    Shadow { offset: [0, y], blur, spread: 0, color: Color32::from_rgba_unmultiplied(ink.0, ink.1, ink.2, (al * 255.0).round() as u8) }
}

/// The tokens of `theme` with `accent`.
pub fn build(theme: ThemeId, accent: Accent) -> Tokens {
    let b = base(theme);
    let fam = family(theme);
    let [acc, acc_hover, acc_press, acc_text, on_acc] = accent.values(fam);
    let ink = |al: f32| if al <= 0.0 { Color32::TRANSPARENT } else { Color32::from_rgba_unmultiplied(b.ink.0, b.ink.1, b.ink.2, (al * 255.0).round() as u8) };
    let [ok, warn, bad, mut info, violet] = b.status.map(hex);
    if accent == Accent::Ocean {
        // Links and info stay different from an Ocean accent.
        info = Accent::Lagoon.values(if fam == Family::Light { Family::Light } else { Family::Dark })[3];
    }
    let text1 = hex(b.text[0]);
    let soft = |c: Color32| alpha(c, b.soft);
    let (on_ok, on_bad, on_violet) = if b.on_dark { (hex(0x04170D), hex(0x1F0607), hex(0x160C33)) } else { (Color32::WHITE, Color32::WHITE, Color32::WHITE) };
    let graphite = accent == Accent::Graphite;
    let accent_soft = if graphite { alpha(text1, 0.08) } else { soft(acc) };
    let focus = match (graphite, fam) {
        (true, _) => alpha(text1, 0.55),
        (false, Family::Contrast) => acc,
        _ => alpha(acc, 0.55),
    };
    let selection = alpha(if graphite { text1 } else { acc }, match fam {
        Family::Dark => 0.35,
        Family::Light => 0.25,
        Family::Contrast => 0.45,
    });
    let shade = match theme {
        ThemeId::Light => NAVY_INK,
        ThemeId::Sand => WARM_INK,
        _ => (0, 0, 0),
    };
    let (e1, e2, e3) = match fam {
        Family::Dark => (
            Elev { key: sh(1, 3, shade, 0.24), ambient: Shadow::NONE },
            Elev { key: sh(6, 18, shade, 0.35), ambient: sh(1, 2, shade, 0.20) },
            Elev { key: sh(16, 48, shade, 0.55), ambient: sh(2, 6, shade, 0.25) },
        ),
        Family::Light => (
            Elev { key: sh(1, 2, shade, 0.06), ambient: sh(1, 3, shade, 0.10) },
            Elev { key: sh(6, 16, shade, 0.10), ambient: sh(2, 4, shade, 0.06) },
            Elev { key: sh(18, 44, shade, 0.16), ambient: sh(4, 12, shade, 0.08) },
        ),
        Family::Contrast => (Elev::NONE, Elev::NONE, Elev::NONE),
    };
    let glow2 = if theme == ThemeId::Sand { alpha(hex(0xC9A46A), b.glow[1]) } else if b.glow[1] > 0.0 { alpha(info, b.glow[1]) } else { Color32::TRANSPARENT };
    let series = if b.light_series {
        [0x2F64C8, 0x7A45C9, 0x0F7A74, 0xAD5317, 0xAD3A7C, 0x4A7518].map(hex)
    } else {
        [0x78AAFF, 0xBE8CFF, 0x5AC8BE, 0xF0A06E, 0xE682BE, 0xA0C86E].map(hex)
    };
    Tokens {
        bg: hex(b.bg),
        sidebar: hex(b.sidebar),
        surface1: hex(b.s1),
        surface2: hex(b.s2),
        surface3: hex(b.s3),
        thumb: hex(b.thumb),
        nav_on: hex(b.nav_on),
        hairline: ink(b.lines[0]),
        hairline_strong: ink(b.lines[1]),
        edge: ink(b.lines[2]),
        card_edge: ink(b.lines[3]),
        hover: ink(b.lines[4]),
        press: ink(b.lines[5]),
        focus,
        text1,
        text2: hex(b.text[1]),
        text3: hex(b.text[2]),
        accent: acc,
        accent_hover: acc_hover,
        accent_press: acc_press,
        accent_soft,
        accent_text: acc_text,
        on_accent: on_acc,
        ok,
        ok_soft: soft(ok),
        warn,
        warn_soft: soft(warn),
        bad,
        bad_soft: soft(bad),
        info,
        info_soft: soft(info),
        violet,
        violet_soft: soft(violet),
        on_ok,
        on_bad,
        on_violet,
        code_bg: hex(b.code_bg),
        frost: b.frost,
        scrim: b.frost,
        selection,
        shimmer: b.shimmer,
        sheen: b.sheen,
        knob: b.knob,
        knob_shadow: b.knob_shadow,
        kbd_shadow: b.kbd_shadow,
        glow1: if b.glow[0] > 0.0 { alpha(acc, b.glow[0]) } else { Color32::TRANSPARENT },
        glow2,
        series,
        e1,
        e2,
        e3,
        soft_alpha: b.soft,
        darkness: if fam == Family::Light { 0.0 } else { 1.0 },
    }
}

// switching -------------------------------------------------------------------------------------------------------------

struct Fade {
    key: (ThemeId, Accent),
    from: Tokens,
    to: Tokens,
    at: Instant,
    landed: bool,
}

thread_local! {
    static CUR: Cell<Tokens> = Cell::new(build(ThemeId::Dark, Accent::Ember));
    static FADE: RefCell<Option<Fade>> = const { RefCell::new(None) };
}

static CHOICE: Mutex<(Choice, Accent)> = Mutex::new((Choice::System, Accent::Ember));
/// What the computer reported last: 0 unknown, 1 dark, 2 light.
static OS_LIGHT: AtomicU8 = AtomicU8::new(0);

/// The tokens on screen this frame (mid-crossfade they are a blend).
pub fn tok() -> Tokens {
    CUR.with(|c| c.get())
}

/// What the person picked (Settings, palette, welcome, env).
pub fn choice() -> (Choice, Accent) {
    *CHOICE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Picks a look; the next frame crossfades to it.
pub fn set_choice(c: Choice, accent: Accent) {
    *CHOICE.lock().unwrap_or_else(|e| e.into_inner()) = (c, accent);
}

/// The theme System stands for right now.
pub fn system_now(ctx: Option<&egui::Context>) -> ThemeId {
    let os = ctx.and_then(|c| c.system_theme()).or(match OS_LIGHT.load(Ordering::Relaxed) {
        1 => Some(egui::Theme::Dark),
        2 => Some(egui::Theme::Light),
        _ => None,
    });
    if os == Some(egui::Theme::Light) { ThemeId::Light } else { ThemeId::Dark }
}

/// The computer said light (true) or dark (false), from a fallback probe (Linux / WSL).
pub fn set_os_light(light: Option<bool>) {
    OS_LIGHT.store(
        match light {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

static PROBING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PROBE_CTX: std::sync::OnceLock<egui::Context> = std::sync::OnceLock::new();

/// Where the window system doesn't report dark/light (Linux X11, WSLg; also asked on Windows and macOS in case the
/// window library has no answer), ask the desktop once, off the UI thread: Windows' own setting (`reg.exe`, also from
/// inside WSL), macOS `defaults read -g AppleInterfaceStyle`, else GNOME's color scheme. Only while System is picked;
/// runs at startup and when the window gets focus back (no polling). A change wakes one frame, which crossfades.
pub fn probe_os_theme(ctx: Option<&egui::Context>) {
    if let Some(c) = ctx {
        let _ = PROBE_CTX.set(c.clone());
    }
    if !cfg!(any(target_os = "linux", windows, target_os = "macos")) || choice().0 != Choice::System || PROBING.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        let light = os_light_probe();
        let before = OS_LIGHT.load(Ordering::Relaxed);
        set_os_light(light);
        if before != OS_LIGHT.load(Ordering::Relaxed)
            && let Some(c) = PROBE_CTX.get()
        {
            c.request_repaint();
        }
        PROBING.store(false, Ordering::Relaxed);
    });
}

/// Runs `prog args` for at most 2 s; its stdout.
fn run_short(prog: &str, args: &[&str]) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window flashing up
    }
    let mut child = cmd.spawn().ok()?;
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(30)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    use std::io::Read;
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

/// Some(true) light, Some(false) dark, None unknown.
fn os_light_probe() -> Option<bool> {
    const REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    if cfg!(windows) {
        return parse_reg_light(&run_short("reg.exe", &["query", REG_KEY, "/v", "AppsUseLightTheme"])?);
    }
    if cfg!(target_os = "macos") {
        // The key is missing (the command prints to stderr, stdout is empty) while the Mac is light.
        return Some(parse_apple_light(&run_short("defaults", &["read", "-g", "AppleInterfaceStyle"])?));
    }
    let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some() || std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists();
    if wsl
        && let Some(out) = run_short("reg.exe", &["query", REG_KEY, "/v", "AppsUseLightTheme"])
        && let Some(v) = parse_reg_light(&out)
    {
        return Some(v);
    }
    let out = run_short("gsettings", &["get", "org.gnome.desktop.interface", "color-scheme"])?;
    parse_gsettings_light(&out)
}

fn parse_reg_light(out: &str) -> Option<bool> {
    let line = out.lines().find(|l| l.contains("AppsUseLightTheme"))?;
    let v = line.split_whitespace().last()?;
    Some(v != "0x0")
}

/// `defaults read -g AppleInterfaceStyle` prints `Dark` in dark mode; light mode has no such key (empty output).
fn parse_apple_light(out: &str) -> bool {
    !out.trim().eq_ignore_ascii_case("dark")
}

fn parse_gsettings_light(out: &str) -> Option<bool> {
    let v = out.trim().trim_matches('\'');
    match v {
        "prefer-dark" => Some(false),
        "prefer-light" | "default" => Some(true),
        _ => None,
    }
}

/// The theme on screen (System resolved).
pub fn current(ctx: Option<&egui::Context>) -> ThemeId {
    match choice().0 {
        Choice::Fixed(t) => t,
        Choice::System => system_now(ctx),
    }
}

/// Dark-family theme on screen (blends during a switch).
pub fn is_dark() -> bool {
    tok().darkness >= 0.5
}

/// First thing each frame: resolve the pick, crossfade toward it, and hand egui's own widgets the blended visuals.
/// No frames are asked for once a switch has landed.
pub fn frame_begin(ctx: &egui::Context) {
    let (_, accent) = choice();
    let id = current(Some(ctx));
    let key = (id, accent);
    FADE.with(|f| {
        let mut f = f.borrow_mut();
        let f = f.get_or_insert_with(|| {
            let t = build(id, accent);
            Fade { key, from: t, to: t, at: Instant::now() - Duration::from_secs(5), landed: false }
        });
        if f.key != key {
            *f = Fade { key, from: tok(), to: build(id, accent), at: Instant::now(), landed: false };
        }
        if f.landed {
            return;
        }
        let e = motion::theme_fade(f.at);
        let cur = if e >= 1.0 { f.to } else { f.from.lerp(&f.to, if motion::level() == motion::Level::Full { motion::in_out(e) } else { motion::linear(e) }) };
        CUR.with(|c| c.set(cur));
        // Light or dark by what is on screen now, not the target: egui's own base look switches mid-fade, not first.
        apply_visuals(ctx, &cur, cur.darkness < 0.5);
        f.landed = e >= 1.0;
    });
}

/// `c` lifted by `k`: lighter on dark themes, darker on light ones (fill-on-fill hovers).
pub fn lift(c: Color32, k: f32) -> Color32 {
    if is_dark() { mix(c, Color32::WHITE, k) } else { mix(c, Color32::BLACK, k * 0.6) }
}

/// Status -> tone: running green, on its way amber, crashed red, everything else quiet.
pub fn tone_of(state: &str) -> Color32 {
    let t = tok();
    match state {
        "running" => t.ok,
        "starting" | "stopping" | "installing" | "degraded" => t.warn,
        "crashed" | "down" => t.bad,
        _ => t.text3,
    }
}

/// The soft fill that goes with `tone_of`.
pub fn soft_of(state: &str) -> Color32 {
    let t = tok();
    match state {
        "running" => t.ok_soft,
        "starting" | "stopping" | "installing" | "degraded" => t.warn_soft,
        "crashed" | "down" => t.bad_soft,
        _ => Color32::TRANSPARENT,
    }
}

// type ------------------------------------------------------------------------------------------------------------------

static INTER_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.subset.ttf");
static INTER_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/Inter-Medium.subset.ttf");
static INTER_SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.subset.ttf");

/// Inter in three weights (egui has no weight axis: one family each), egui's own fonts behind it for symbols. Logs
/// (monospace) fall back to Inter for the marks dev servers print that Hack lacks (✓).
pub fn install_fonts(ctx: &egui::Context) {
    use std::sync::Arc;
    let mut f = egui::FontDefinitions::default();
    let fallbacks = f.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    for (name, bytes) in [("inter-regular", INTER_REGULAR), ("inter-medium", INTER_MEDIUM), ("inter-semibold", INTER_SEMIBOLD)] {
        f.font_data.insert(name.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    f.families.entry(FontFamily::Monospace).or_default().insert(1, "inter-regular".into());
    let with = |first: &str| std::iter::once(first.to_string()).chain(fallbacks.iter().cloned()).collect::<Vec<_>>();
    f.families.insert(FontFamily::Proportional, with("inter-regular"));
    f.families.insert(FontFamily::Name("medium".into()), with("inter-medium"));
    f.families.insert(FontFamily::Name("semibold".into()), with("inter-semibold"));
    ctx.set_fonts(f);
}

pub fn regular(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("medium".into()))
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

/// The type scale.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Type {
    Title,
    Heading,
    Body,
    Label,
    Name,
    Caption,
    Micro,
}

pub fn font(t: Type) -> FontId {
    match t {
        Type::Title => semibold(22.0),
        Type::Heading => semibold(15.5),
        Type::Body => regular(14.0),
        Type::Label => medium(13.5),
        Type::Name => semibold(14.5),
        Type::Caption => regular(12.5),
        Type::Micro => medium(11.0),
    }
}

fn spacing_of(t: Type) -> f32 {
    match t {
        Type::Title => -0.2,
        Type::Micro => 0.6,
        _ => 0.0,
    }
}

/// Text in a role of the type scale.
pub fn rt(text: impl Into<String>, t: Type, color: Color32) -> RichText {
    let s: String = text.into();
    RichText::new(if t == Type::Micro { s.to_uppercase() } else { s }).font(font(t)).color(color)
}

/// Like [`rt`], with the role's letter spacing (titles tighter, micro headers wider).
pub fn job(text: &str, t: Type, color: Color32) -> LayoutJob {
    let s = if t == Type::Micro { text.to_uppercase() } else { text.to_string() };
    let mut j = LayoutJob::default();
    j.append(&s, 0.0, egui::TextFormat { font_id: font(t), color, extra_letter_spacing: spacing_of(t), ..Default::default() });
    j
}

// motion ----------------------------------------------------------------------------------------------------------------

/// Durations, easings and the repaint rule. Every helper honours the Motion setting (Full / Calm / Off).
pub mod motion {
    use eframe::egui;
    use std::hash::Hash;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::time::{Duration, Instant};

    pub const INSTANT: f32 = 0.08;
    pub const FAST: f32 = 0.12;
    pub const BASE: f32 = 0.18;
    pub const SLOW: f32 = 0.26;
    pub const THEME: f32 = 0.32;
    pub const LAZY: f32 = 0.42;
    pub const RIPPLE: f32 = 0.9;
    pub const SHIMMER: f32 = 1.4;
    pub const LIFT: f32 = 2.0;
    pub const PRESS: f32 = 0.97;
    pub const POP: f32 = 0.96;

    /// How much moves.
    #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
    pub enum Level {
        /// Everything moves: pages slide, lists settle, counts tick.
        Full,
        /// Fewer, shorter animations: fades in place, no slides or bounces.
        Calm,
        /// Nothing moves.
        Off,
    }

    impl Level {
        pub fn parse(s: &str) -> Option<Level> {
            Some(match s.trim().to_ascii_lowercase().as_str() {
                "full" => Level::Full,
                "calm" | "reduced" => Level::Calm,
                "off" | "none" => Level::Off,
                _ => return None,
            })
        }
    }

    static LEVEL: AtomicU8 = AtomicU8::new(0);
    /// An effect runs: draw the next frame.
    static WANT: AtomicBool = AtomicBool::new(false);
    /// A loop (spinner, shimmer, sheen) is on screen.
    static LOOP: AtomicBool = AtomicBool::new(false);

    pub fn level() -> Level {
        match LEVEL.load(Ordering::Relaxed) {
            1 => Level::Calm,
            2 => Level::Off,
            _ => Level::Full,
        }
    }

    pub fn set_level(l: Level) {
        LEVEL.store(
            match l {
                Level::Full => 0,
                Level::Calm => 1,
                Level::Off => 2,
            },
            Ordering::Relaxed,
        );
    }

    /// Calm or Off: no movement, only (short) fades.
    pub fn reduced() -> bool {
        level() != Level::Full
    }

    /// Nothing moves at all.
    pub fn off() -> bool {
        level() == Level::Off
    }


    /// The env override (FORGE_MOTION, FORGE_REDUCED_MOTION), if any.
    pub fn from_env() -> Option<Level> {
        if let Some(l) = std::env::var("FORGE_MOTION").ok().and_then(|v| Level::parse(&v)) {
            return Some(l);
        }
        std::env::var_os("FORGE_REDUCED_MOTION").is_some_and(|v| v != "0").then_some(Level::Calm)
    }

    /// The saved level, unless the environment says otherwise.
    pub fn init(saved: Level) {
        set_level(from_env().unwrap_or(saved));
    }

    pub fn linear(t: f32) -> f32 {
        t.clamp(0.0, 1.0)
    }

    pub fn out(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        1.0 - (1.0 - t).powi(3)
    }

    /// "Emphasized": palette, modals, page in.
    pub fn out_quint(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        1.0 - (1.0 - t).powi(5)
    }

    /// Slides.
    pub fn in_out(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
    }

    /// Pops: overshoots a little, then settles.
    pub fn back(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        let c = 1.2;
        1.0 + (c + 1.0) * (t - 1.0).powi(3) + c * (t - 1.0).powi(2)
    }

    /// A damped spring on a 0..~0.7 s clock: overshoots ~12 %, settles by 0.6 s.
    pub fn spring(secs: f32) -> f32 {
        if secs <= 0.0 { 0.0 } else { 1.0 - (-7.0 * secs).exp() * (11.0 * secs).cos() }
    }

    /// Ask for the next frame (an effect is running).
    pub fn keep() {
        WANT.store(true, Ordering::Relaxed);
    }

    /// A loop is on screen this frame (spinner, shimmer): frames keep coming at 30 fps while focused. Never with
    /// motion Off.
    pub fn keep_loop() {
        if !off() {
            LOOP.store(true, Ordering::Relaxed);
        }
    }

    /// Progress 0..1 of a movement that started at `since` and lasts `dur`; keeps frames coming only while it runs.
    /// Calm and Off: done at once.
    pub fn progress(since: Instant, dur: f32) -> f32 {
        if reduced() {
            return 1.0;
        }
        let t = since.elapsed().as_secs_f32() / dur.max(1e-3);
        if t < 1.0 {
            keep();
        }
        t.clamp(0.0, 1.0)
    }

    /// A fade: like `progress`, but Calm keeps a short crossfade (0.08 s) instead of none. Off: instant.
    pub fn fade(since: Instant, dur: f32) -> f32 {
        let dur = match level() {
            Level::Full => dur,
            Level::Calm => dur.min(INSTANT),
            Level::Off => return 1.0,
        };
        let t = since.elapsed().as_secs_f32() / dur.max(1e-3);
        if t < 1.0 {
            keep();
        }
        t.clamp(0.0, 1.0)
    }

    /// The theme crossfade's progress (0..1). Full 0.32 s, Calm 0.12 s, Off instant.
    pub fn theme_fade(since: Instant) -> f32 {
        let dur = match level() {
            Level::Full => THEME,
            Level::Calm => FAST,
            Level::Off => return 1.0,
        };
        let t = since.elapsed().as_secs_f32() / dur;
        if t < 1.0 {
            keep();
        }
        t.clamp(0.0, 1.0)
    }

    fn hover_dur(dur: f32) -> f32 {
        match level() {
            Level::Full => dur,
            Level::Calm => dur.min(0.06),
            Level::Off => 0.0,
        }
    }

    /// egui's state-driven animation (repaints only while it moves). Calm: 0.06 s at most; Off: instant.
    pub fn anim(ctx: &egui::Context, id: egui::Id, on: bool, dur: f32) -> f32 {
        ctx.animate_bool_with_time(id, on, hover_dur(dur))
    }

    #[derive(Clone, Copy)]
    struct Tween {
        from: f32,
        to: f32,
        at: Instant,
        dur: f32,
    }

    /// An eased tween to `target` (egui's own value animation is linear). When the target changes it starts from the
    /// value on screen now. Frames only while it runs. Calm/Off: jumps.
    pub fn tween(ctx: &egui::Context, id: egui::Id, target: f32, dur: f32, ease: fn(f32) -> f32) -> f32 {
        let now = Instant::now();
        let prev: Option<Tween> = ctx.data(|d| d.get_temp(id));
        let tw = match prev {
            None => Tween { from: target, to: target, at: now - Duration::from_secs(5), dur },
            Some(tw) if tw.to == target => tw,
            Some(tw) => {
                let shown = value_of(&tw, ease);
                Tween { from: shown, to: target, at: now, dur }
            }
        };
        if prev.is_none_or(|p| p.to != tw.to) {
            ctx.data_mut(|d| d.insert_temp(id, tw));
        }
        if reduced() {
            return target;
        }
        let v = value_of(&tw, ease);
        if tw.at.elapsed().as_secs_f32() < tw.dur {
            keep();
        }
        v
    }

    fn value_of(tw: &Tween, ease: fn(f32) -> f32) -> f32 {
        let t = tw.at.elapsed().as_secs_f32() / tw.dur.max(1e-3);
        if t >= 1.0 { tw.to } else { tw.from + (tw.to - tw.from) * ease(t) }
    }

    /// The value a tween shows now (None before its first frame).
    pub fn shown(ctx: &egui::Context, id: egui::Id) -> Option<f32> {
        let tw: Option<Tween> = ctx.data(|d| d.get_temp(id));
        tw.map(|tw| value_of(&tw, out))
    }

    /// A stretchy indicator span (tab underline, segmented thumb, sidebar bar): the edge in the direction of travel
    /// leads (FAST), the other trails (BASE), so the bar stretches and then catches up. Calm/Off: jumps.
    pub fn stretch(ctx: &egui::Context, id: egui::Id, lo: f32, hi: f32) -> (f32, f32) {
        let now_lo = shown(ctx, id.with("lo")).unwrap_or(lo);
        let forward = lo > now_lo;
        let l = tween(ctx, id.with("lo"), lo, if forward { BASE } else { FAST }, out);
        let h = tween(ctx, id.with("hi"), hi, if forward { FAST } else { BASE }, out);
        (l, h.max(l + 4.0))
    }

    /// A one-shot effect clock: `fire` records now.
    pub fn fire(ctx: &egui::Context, id: egui::Id) {
        ctx.data_mut(|d| d.insert_temp(id, Instant::now()));
    }

    pub fn since(ctx: &egui::Context, id: egui::Id) -> Option<Instant> {
        ctx.data(|d| d.get_temp(id))
    }

    /// Since when a loop (spinner, shimmer) has been on screen without a break.
    static LOOP_SINCE: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

    /// Once per frame, last: turn what the frame asked for into at most one repaint request. Loops only run while
    /// the window has focus; Calm slows them to one frame a second; Off has none. A loop that has turned for 10 s
    /// drops from 30 to 10 frames a second (a long wait doesn't need to be smooth).
    /// How often a loop (spinner, shimmer) repaints: 30 fps, 10 fps once it has run long, 1 fps in calm motion.
    fn loop_frame_ms(reduced: bool, looping_secs: f32) -> u64 {
        if reduced {
            1000
        } else if looping_secs > 10.0 {
            100
        } else {
            33
        }
    }

    pub fn frame_end(ctx: &egui::Context) {
        let want = WANT.swap(false, Ordering::Relaxed);
        let looping = LOOP.swap(false, Ordering::Relaxed);
        let focused = ctx.input(|i| i.viewport().focused) != Some(false);
        let looped = {
            let mut s = LOOP_SINCE.lock().unwrap();
            if looping && focused {
                s.get_or_insert_with(Instant::now).elapsed().as_secs_f32()
            } else {
                *s = None;
                0.0
            }
        };
        if want {
            ctx.request_repaint();
        } else if looping && focused && !off() {
            ctx.request_repaint_after(Duration::from_millis(loop_frame_ms(reduced(), looped)));
        }
    }
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}


/// Paints a soft shadow under `r`.
pub fn paint_shadow(p: &Painter, r: Rect, radius: u8, s: impl Into<Elev>) {
    let e: Elev = s.into();
    if e.ambient.color.a() > 0 {
        p.add(e.ambient.as_shape(r, CornerRadius::same(radius)));
    }
    if e.key.color.a() > 0 {
        p.add(e.key.as_shape(r, CornerRadius::same(radius)));
    }
}

// drawing basics ----------------------------------------------------------------------------------------------------------

/// A soft radial light: `color` in the middle fading to nothing at `radius`.
pub fn glow(p: &Painter, c: Pos2, radius: f32, color: Color32) {
    radial(p, c, c, radius, color, Color32::TRANSPARENT);
}

/// A disc of `radius` around `c`, shaded from `inner` at `light` to `outer` at the rim.
pub fn radial(p: &Painter, light: Pos2, c: Pos2, radius: f32, inner: Color32, outer: Color32) {
    if radius <= 0.5 {
        return;
    }
    let mut m = Mesh::default();
    m.colored_vertex(light, inner);
    let n = 48;
    for k in 0..=n {
        let a = k as f32 / n as f32 * TAU;
        m.colored_vertex(c + vec2(a.cos(), a.sin()) * radius, outer);
    }
    for k in 1..=n as u32 {
        m.add_triangle(0, k, k + 1);
    }
    p.add(Shape::mesh(m));
}

/// The page behind the welcome: near-black with two still, soft lights.
pub fn backdrop(p: &Painter, r: Rect) {
    let t = tok();
    p.rect_filled(r, CornerRadius::ZERO, t.bg);
    let big = r.width().max(r.height());
    glow(p, r.left_top() + vec2(r.width() * 0.08, r.height() * 0.02), big * 0.6, t.glow1);
    glow(p, r.right_bottom() - vec2(r.width() * 0.06, r.height() * 0.04), big * 0.55, t.glow2);
}

/// Forge's mark: an ember with a spark in it. Static.
pub fn logo(p: &Painter, c: Pos2, r: f32) {
    // The brand mark looks the same in every theme and accent.
    const EMBER: Color32 = Color32::from_rgb(255, 138, 76);
    const EMBER_LIGHT: Color32 = Color32::from_rgb(255, 160, 107);
    const EMBER_DEEP: Color32 = Color32::from_rgb(242, 118, 58);
    glow(p, c, r * 2.6, EMBER.gamma_multiply(0.14));
    radial(p, c - vec2(r * 0.3, r * 0.35), c, r, EMBER_LIGHT, EMBER_DEEP);
    let s = r * 0.62;
    let w = Color32::from_rgb(255, 246, 236);
    p.add(Shape::convex_polygon(vec![c + vec2(0.0, -s), c + vec2(s * 0.2, 0.0), c + vec2(0.0, s), c + vec2(-s * 0.2, 0.0)], w, Stroke::NONE));
    p.add(Shape::convex_polygon(vec![c + vec2(-s * 0.62, 0.0), c + vec2(0.0, -s * 0.16), c + vec2(s * 0.62, 0.0), c + vec2(0.0, s * 0.16)], w, Stroke::NONE));
}

/// An arc spinner (a loop: only while something is in progress). Calm motion: three dots, once a second.
pub fn spin_at(p: &Painter, c: Pos2, r: f32, time: f32, color: Color32) {
    motion::keep_loop();
    if motion::reduced() {
        let lit = (time as i64).rem_euclid(3);
        for k in 0..3 {
            p.circle_filled(c + vec2((k as f32 - 1.0) * r * 0.8, 0.0), (r * 0.22).max(1.2), color.gamma_multiply(if k == lit { 1.0 } else { 0.35 }));
        }
        return;
    }
    let start = time * 5.0;
    let sweep = 3.6 + 0.9 * (time * 2.0).sin();
    let pts: Vec<Pos2> = (0..=28)
        .map(|k| {
            let a = start + sweep * k as f32 / 28.0;
            c + vec2(a.cos(), a.sin()) * r
        })
        .collect();
    p.circle_stroke(c, r, Stroke::new(2.0, color.gamma_multiply(0.15)));
    p.add(PathShape::line(pts, Stroke::new(2.0, color)));
}

/// An inline spinner the height of a line of text (something is in progress: setting up, installing).
pub fn spinner(ui: &mut egui::Ui, size: f32, color: Color32) -> Response {
    let (r, resp) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if ui.is_rect_visible(r) {
        spin_at(ui.painter(), r.center(), size * 0.38, ui.input(|i| i.time) as f32, color);
    }
    resp
}

/// A check mark drawn up to `progress` (0..1).
pub fn check(p: &Painter, c: Pos2, r: f32, color: Color32, progress: f32, width: f32) {
    if progress <= 0.0 {
        return;
    }
    let a = c + vec2(-0.85, 0.05) * r;
    let b = c + vec2(-0.25, 0.65) * r;
    let d = c + vec2(0.9, -0.6) * r;
    let l1 = a.distance(b);
    let l2 = b.distance(d);
    let len = (l1 + l2) * progress.clamp(0.0, 1.0);
    let mut pts = vec![a];
    if len <= l1 {
        pts.push(a + (b - a) * (len / l1));
    } else {
        pts.push(b);
        pts.push(b + (d - b) * ((len - l1) / l2));
    }
    p.add(PathShape::line(pts, Stroke::new(width, color)));
}

/// A project's or service's status: a dot by tone, a soft halo while running or crashed, an arc while on its way,
/// and one ripple when it just changed.
pub fn status_dot(p: &Painter, c: Pos2, state: &str, changed: Option<Instant>, time: f32) {
    let col = tone_of(state);
    if let Some(at) = changed {
        let t = motion::progress(at, motion::RIPPLE);
        if t < 1.0 {
            let e = motion::out(t);
            p.circle_stroke(c, 4.0 + 10.0 * e, Stroke::new(1.5, col.gamma_multiply(0.7 * (1.0 - t))));
        }
    }
    match state {
        "running" | "crashed" | "down" | "degraded" => {
            p.circle_filled(c, 8.0, soft_of(state));
            p.circle_filled(c, 4.0, col);
        }
        "starting" | "stopping" | "installing" => {
            spin_at(p, c, 6.5, time, col);
            p.circle_filled(c, 2.5, col);
        }
        _ => {
            p.circle_filled(c, 3.5, col);
        }
    }
}

// buttons ----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerSoft,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    Sm,
    Md,
    Lg,
}

pub type Icon = fn(&Painter, Rect, Color32);

/// (height, padding x, font, radius) of a button size.
fn dims(size: Size) -> (f32, f32, FontId, u8) {
    match size {
        Size::Sm => (28.0, 10.0, medium(12.5), 7),
        Size::Md => (32.0, 12.0, medium(13.5), 8),
        Size::Lg => (40.0, 18.0, semibold(14.5), 10),
    }
}

/// (fill, text) of a button kind at hover `h` (0..1).
fn colors(kind: Kind, h: f32, down: bool) -> (Color32, Color32) {
    let t = tok();
    match kind {
        Kind::Primary => (if down { t.accent_press } else { mix(t.accent, t.accent_hover, h) }, t.on_accent),
        Kind::Secondary => (mix(t.surface3, lift(t.surface3, 0.06), h), t.text1),
        Kind::Ghost => (t.hover.gamma_multiply(1.6 * h), mix(t.text2, t.text1, h)),
        Kind::Danger => (mix(t.bad, lift(t.bad, 0.12), h), t.on_bad),
        Kind::DangerSoft => (mix(t.bad_soft, alpha(t.bad, t.soft_alpha * 1.8), h), t.bad),
    }
}

/// The width a button needs.
pub fn button_width(ui: &egui::Ui, label: &str, icon: bool, size: Size) -> f32 {
    let (_, pad, f, _) = dims(size);
    let g = ui.painter().layout_no_wrap(label.to_string(), f, Color32::PLACEHOLDER);
    let w = pad * 2.0 + g.size().x + if icon { 20.0 } else { 0.0 };
    let w = if size == Size::Lg { w.max(120.0) } else { w };
    // A long label never pushes the button past the room it has (the label is cut with an ellipsis).
    w.min(ui.available_width().max(MIN_WIDGET_W))
}

/// The least width a capped widget (button, chip, pill) is squeezed to.
const MIN_WIDGET_W: f32 = 72.0;

pub fn button(ui: &mut egui::Ui, label: &str, kind: Kind, size: Size) -> Response {
    btn(ui, None, label, kind, size, true, false)
}

pub fn button_icon(ui: &mut egui::Ui, icon: Icon, label: &str, kind: Kind, size: Size) -> Response {
    btn(ui, Some(icon), label, kind, size, true, false)
}

/// The one button: any kind and size, an optional leading icon, disabled (40 % and no hover) or busy (a spinner in
/// place of the icon, same width, so nothing jumps).
pub fn btn(ui: &mut egui::Ui, icon: Option<Icon>, label: &str, kind: Kind, size: Size, enabled: bool, busy: bool) -> Response {
    let (h_px, pad, f, radius) = dims(size);
    let w = button_width(ui, label, icon.is_some() || busy, size);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h_px), if enabled && !busy { Sense::click() } else { Sense::hover() });
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let ctx = ui.ctx().clone();
    let live = enabled && !busy;
    let h = motion::anim(&ctx, resp.id.with("h"), live && resp.hovered(), motion::FAST);
    let down = live && resp.is_pointer_button_down_on();
    let r = Rect::from_center_size(rect.center(), rect.size() * press_scale(&ctx, resp.id, down));
    let mut p = ui.painter().clone();
    if !enabled {
        p.set_opacity(0.4);
    }
    let (fill, fg) = colors(kind, h, down);
    if kind == Kind::Primary && h > 0.0 {
        paint_shadow(&p, r, radius, Shadow { offset: [0, 2], blur: 12, spread: 0, color: tok().accent.gamma_multiply(0.25 * h) });
    }
    p.rect_filled(r, CornerRadius::same(radius), fill);
    let lead = if icon.is_some() || busy { 20.0 } else { 0.0 };
    let g = crate::ui::text::clipped(&p, label, f, fg, rect.width() - pad * 2.0 - lead);
    // The label and icon stay on whole pixels at the button's own place while the fill presses and springs back:
    // scaled with it, text snapped back and forth a pixel per frame (a visible wobble, worst at 125 %/150 % Windows
    // scaling).
    let x = (rect.center().x - (g.size().x + lead) / 2.0).round();
    let cy = rect.center().y;
    if busy {
        spin_at(&p, pos2(x + 6.0, cy), 5.5, ui.input(|i| i.time) as f32, fg);
    } else if let Some(ic) = icon {
        ic(&p, Rect::from_center_size(pos2(x + 6.0, cy), vec2(14.0, 14.0)), fg);
    }
    let _ = pad;
    p.galley(pos2(x + lead, (cy - g.size().y / 2.0).round()), g, fg);
    // Reached with Tab (a click never gives a button focus): a ring outside it, thicker in High contrast.
    if live && resp.has_focus() {
        let w = if current(Some(&ctx)) == ThemeId::Contrast { 3.0 } else { 2.0 };
        p.rect_stroke(r.expand(2.0), CornerRadius::same(radius.saturating_add(2)), Stroke::new(w, tok().focus), StrokeKind::Outside);
    }
    if live { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
}

/// A pressed control shrinks to 0.97 and springs back past 1 on release (Calm/Off: no scale, color only).
pub fn press_scale(ctx: &egui::Context, id: Id, down: bool) -> f32 {
    if motion::reduced() {
        return 1.0;
    }
    let was: bool = ctx.data(|d| d.get_temp(id.with("was-down"))).unwrap_or(false);
    if was != down {
        ctx.data_mut(|d| d.insert_temp(id.with("was-down"), down));
        if was && !down {
            motion::fire(ctx, id.with("rel"));
        }
    }
    let p = motion::anim(ctx, id.with("p"), down, 0.06);
    if !down && let Some(at) = motion::since(ctx, id.with("rel")) {
        let age = at.elapsed().as_secs_f32();
        if age < 0.4 {
            motion::keep();
            return motion::PRESS + (1.0 - motion::PRESS) * motion::spring(age);
        }
    }
    1.0 - (1.0 - motion::PRESS) * p
}

/// The accent button for rows and headers.
pub fn small_primary(ui: &mut egui::Ui, label: &str) -> Response {
    button(ui, label, Kind::Primary, Size::Md)
}

pub fn ghost(ui: &mut egui::Ui, label: &str) -> Response {
    button(ui, label, Kind::Ghost, Size::Md)
}

/// A square icon button (more, close, stop, external): quiet until hovered.
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, tip: &str) -> Response {
    let (r, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    icon_button_paint(ui, r, &resp, icon, false);
    resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip)
}

/// Paints an icon button into `r` for `resp` (`danger` turns it red on hover).
pub fn icon_button_paint(ui: &egui::Ui, r: Rect, resp: &Response, icon: Icon, danger: bool) {
    let t = tok();
    let h = motion::anim(ui.ctx(), resp.id.with("h"), resp.hovered(), motion::FAST);
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(resp));
    let hh = if open { 1.0 } else { h };
    if hh > 0.0 {
        ui.painter().rect_filled(r, CornerRadius::same(8), if danger { t.bad_soft.gamma_multiply(hh) } else { mix(Color32::TRANSPARENT, t.surface3, hh) });
    }
    let col = if danger { mix(t.text2, t.bad, hh) } else { mix(t.text2, t.text1, hh) };
    icon(ui.painter(), Rect::from_center_size(r.center(), vec2(16.0, 16.0)), col);
}

/// A switch: the knob springs across.
pub fn toggle(ui: &mut egui::Ui, on: &mut bool, label: &str) -> Response {
    let t = tok();
    let g = ui.painter().layout_no_wrap(label.to_string(), regular(13.5), t.text2);
    let (r, mut resp) = ui.allocate_exact_size(vec2(g.size().x + if label.is_empty() { 34.0 } else { 46.0 }, 24.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let id = resp.id.with("flip");
    let since: Option<(bool, Instant)> = ui.ctx().data(|d| d.get_temp(id));
    let since = match since {
        Some((v, at)) if v == *on => at,
        Some(_) => {
            let now = Instant::now();
            ui.ctx().data_mut(|d| d.insert_temp(id, (*on, now)));
            now
        }
        None => {
            let long_ago = Instant::now() - Duration::from_secs(5);
            ui.ctx().data_mut(|d| d.insert_temp(id, (*on, long_ago)));
            long_ago
        }
    };
    let k = if motion::reduced() { 1.0 } else { motion::spring(since.elapsed().as_secs_f32()).min(1.06) };
    if !motion::reduced() && since.elapsed().as_secs_f32() < 0.7 {
        motion::keep();
    }
    let pos = if *on { k } else { 1.0 - k };
    let p = ui.painter();
    let track = Rect::from_min_size(pos2(r.right() - 34.0, r.center().y - 10.0), vec2(34.0, 20.0));
    p.rect_filled(track, CornerRadius::same(10), mix(t.surface3, t.accent, pos.clamp(0.0, 1.0)));
    let knob = pos2(track.left() + 10.0 + 14.0 * pos, track.center().y);
    p.circle_filled(knob + vec2(0.0, 1.0), 8.0, t.knob_shadow);
    p.circle_filled(knob, 8.0, t.knob);
    if !label.is_empty() {
        p.galley(pos2(r.left(), r.center().y - g.size().y / 2.0), g, t.text2);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// A left-to-right row as tall as a segmented control or a field (32 px), items centred in it. `ui.horizontal` is only
/// `interact_size.y` tall, so a taller widget in it is centred on that thin row and sticks out above into what came
/// before (the phone card's address under "Network").
pub fn tall_row<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 32.0), egui::Layout::left_to_right(egui::Align::Center), add)
}

/// A segmented control: a thumb slides between the options. Returns true when the pick changed.
pub fn segmented(ui: &mut egui::Ui, id: Id, items: &[(&str, Option<usize>)], cur: &mut usize) -> bool {
    segmented_tinted(ui, id, items, cur, None)
}

/// `segmented` whose picked segment also carries a colour (permissions: Allow green, Ask amber, Off plain), so the
/// choice reads at a glance in every theme, not only by the thumb's small lift.
pub fn segmented_tinted(ui: &mut egui::Ui, id: Id, items: &[(&str, Option<usize>)], cur: &mut usize, tint: Option<&dyn Fn(usize) -> Option<Color32>>) -> bool {
    let t = tok();
    let pad = 3.0;
    let galleys: Vec<_> = items
        .iter()
        .map(|(l, n)| {
            let g = ui.painter().layout_no_wrap(l.to_string(), medium(13.0), t.text1);
            let c = n.map(|n| ui.painter().layout_no_wrap(count(ui.ctx(), id.with(("n", l)), n as i64).max(0).to_string(), medium(12.0), t.text3));
            (g, c)
        })
        .collect();
    let widths: Vec<f32> = galleys.iter().map(|(g, c)| g.size().x + c.as_ref().map(|c| c.size().x + 6.0).unwrap_or(0.0) + 24.0).collect();
    let total = widths.iter().sum::<f32>() + pad * 2.0;
    let (r, _) = ui.allocate_exact_size(vec2(total, 32.0), Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(r, CornerRadius::same(9), t.surface3);
    let mut x = r.left() + pad;
    let mut rects = vec![];
    for w in &widths {
        rects.push(Rect::from_min_size(pos2(x, r.top() + pad), vec2(*w, r.height() - pad * 2.0)));
        x += w;
    }
    // `cur` past the end: none is picked (no thumb), and a click on any of them counts.
    let sel = *cur;
    if let Some(target) = rects.get(sel).copied() {
        let (tl, tr) = motion::stretch(ui.ctx(), id.with("thumb"), target.left(), target.right());
        let thumb = Rect::from_min_max(pos2(tl, r.top() + pad), pos2(tr.max(tl + 24.0), r.bottom() - pad));
        paint_shadow(&p, thumb, 7, t.e1);
        p.rect_filled(thumb, CornerRadius::same(7), t.thumb);
        if let Some(c) = tint.and_then(|f| f(sel)) {
            p.rect_filled(thumb, CornerRadius::same(7), c.gamma_multiply(0.16));
            p.rect_stroke(thumb, CornerRadius::same(7), Stroke::new(1.2, c), egui::StrokeKind::Inside);
        }
    }
    let mut changed = false;
    for (k, ((g, c), q)) in galleys.into_iter().zip(rects.iter()).enumerate() {
        let resp = ui.interact(*q, id.with(("seg", k)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        let h = motion::anim(ui.ctx(), resp.id.with("h"), resp.hovered(), motion::FAST);
        let on = k == sel;
        let col = if on { t.text1 } else { mix(t.text2, t.text1, h) };
        let cw = c.as_ref().map(|c| c.size().x + 6.0).unwrap_or(0.0);
        let gx = q.center().x - (g.size().x + cw) / 2.0;
        let gy = q.center().y - g.size().y / 2.0;
        let gw = g.size().x;
        p.galley(pos2(gx, gy), g, col);
        if let Some(c) = c {
            p.galley(pos2(gx + gw + 6.0, q.center().y - c.size().y / 2.0), c, t.text3);
        }
        if resp.clicked() && !on {
            *cur = k;
            changed = true;
        }
    }
    changed
}

/// Tabs with one accent underline that slides to the active one, over a full-width hairline. `chevron` marks a tab that
/// opens a menu. Returns every tab's response (to hang a menu on one) and the clicked index.
/// The gap between two tabs of a [`tab_bar`].
pub const TAB_GAP: f32 = 2.0;

pub fn tab_bar(ui: &mut egui::Ui, id: Id, tabs: &[(&str, bool)], active: Option<usize>) -> (Vec<Response>, Option<usize>) {
    let t = tok();
    let mut out = vec![];
    let mut clicked = None;
    // Wraps onto a second row when the tabs don't fit (many packages installed, a narrow window).
    let row = ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(TAB_GAP, 0.0);
        for (k, (label, chev)) in tabs.iter().enumerate() {
            let g = ui.painter().layout_no_wrap(label.to_string(), medium(13.5), t.text1);
            let extra = if *chev { 16.0 } else { 0.0 };
            let (r, resp) = ui.allocate_exact_size(vec2(g.size().x + 24.0 + extra, 38.0), Sense::click());
            let h = motion::anim(ui.ctx(), resp.id.with("h"), resp.hovered(), motion::FAST);
            let on = active == Some(k);
            let col = if on { t.text1 } else { mix(t.text2, t.text1, h) };
            let tx = r.left() + 12.0;
            if h > 0.0 && !on {
                ui.painter().rect_filled(r.shrink2(vec2(2.0, 5.0)), CornerRadius::same(7), t.hover.gamma_multiply(h));
            }
            ui.painter().galley(pos2(tx, r.center().y - g.size().y / 2.0 - 1.0), g.clone(), col);
            if *chev {
                icon_chevron(ui.painter(), Rect::from_center_size(pos2(tx + g.size().x + 10.0, r.center().y), vec2(10.0, 10.0)), col);
            }
            if resp.clicked() {
                clicked = Some(k);
            }
            out.push(resp.on_hover_cursor(CursorIcon::PointingHand));
        }
    });
    let bottom = row.response.rect.bottom();
    ui.painter().rect_filled(Rect::from_min_size(pos2(ui.min_rect().left(), bottom), vec2(ui.max_rect().width(), 1.0)), CornerRadius::ZERO, t.hairline);
    if let Some(a) = active.and_then(|a| out.get(a)) {
        let (l, r) = motion::stretch(ui.ctx(), id.with("bar"), a.rect.left() + 10.0, a.rect.right() - 10.0);
        ui.painter().rect_filled(Rect::from_min_max(pos2(l, a.rect.bottom() - 1.0), pos2(r, a.rect.bottom() + 1.0)), CornerRadius::same(1), t.accent);
    }
    ui.add_space(2.0);
    (out, clicked)
}

/// A text field in the app's look (surface fill, accent ring when focused).
pub fn text_input(ui: &mut egui::Ui, s: &mut String, hint: &str, width: f32) -> Response {
    ui.add(egui::TextEdit::singleline(s).hint_text(hint).desired_width(width).margin(vec2(10.0, 7.0)).font(regular(13.5)))
}

/// A search field: icon at the left, the `/` key cap at the right while empty. `focus` asks for the keyboard.
pub fn search_input(ui: &mut egui::Ui, s: &mut String, hint: &str, width: f32, focus: &mut bool) -> Response {
    let t = tok();
    let r = ui.add(
        egui::TextEdit::singleline(s)
            .hint_text(RichText::new(hint).color(t.text3))
            .desired_width(width - 40.0)
            .margin(egui::Margin { left: 32, right: 30, top: 7, bottom: 7 })
            .font(regular(13.5)),
    );
    if *focus {
        r.request_focus();
        *focus = false;
    }
    icon_search(ui.painter(), Rect::from_center_size(pos2(r.rect.left() + 17.0, r.rect.center().y), vec2(14.0, 14.0)), t.text3);
    if s.is_empty() && !r.has_focus() {
        kbd_at(ui.painter(), pos2(r.rect.right() - 24.0, r.rect.center().y), "/");
    }
    if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        s.clear();
    }
    r
}

/// A key cap, its left edge at `at.x`, centered on `at.y`. Returns its rect.
pub fn kbd_at(p: &Painter, at: Pos2, text: &str) -> Rect {
    let t = tok();
    let g = p.layout_no_wrap(text.to_string(), FontId::monospace(11.0), t.text2);
    let r = Rect::from_min_size(pos2(at.x, at.y - 9.0), vec2((g.size().x + 10.0).max(18.0), 18.0));
    p.rect_filled(r.translate(vec2(0.0, 1.0)), CornerRadius::same(4), t.kbd_shadow);
    p.rect_filled(r, CornerRadius::same(4), t.surface3);
    p.galley(pos2(r.center().x - g.size().x / 2.0, r.center().y - g.size().y / 2.0), g, t.text2);
    r
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Neutral,
    Ok,
    Warn,
    Bad,
    Accent,
}

fn tone_colors(tone: Tone) -> (Color32, Color32) {
    let t = tok();
    match tone {
        Tone::Neutral => (t.surface3, t.text2),
        Tone::Ok => (t.ok_soft, t.ok),
        Tone::Warn => (t.warn_soft, t.warn),
        Tone::Bad => (t.bad_soft, t.bad),
        Tone::Accent => (t.accent_soft, t.accent_text),
    }
}

/// A small pill label: soft fill, strong text.
pub fn badge(ui: &mut egui::Ui, text: &str, tone: Tone) -> Response {
    let cap = ui.available_width().max(MIN_WIDGET_W) - 16.0;
    let g = crate::ui::text::clipped(ui.painter(), text, medium(11.5), Color32::PLACEHOLDER, cap);
    let (r, resp) = ui.allocate_exact_size(g.size() + vec2(16.0, 6.0), Sense::hover());
    badge_at_max(ui.painter(), r.min, text, tone, cap);
    resp.on_hover_text(text)
}

/// Paints a badge with its top-left at `at`; returns its rect.
pub fn badge_at(p: &Painter, at: Pos2, text: &str, tone: Tone) -> Rect {
    badge_at_max(p, at, text, tone, 360.0)
}

/// [`badge_at`] with its text cut to `max_w` (a long status never makes a badge wider than that).
pub fn badge_at_max(p: &Painter, at: Pos2, text: &str, tone: Tone, max_w: f32) -> Rect {
    let (fill, fg) = tone_colors(tone);
    let g = crate::ui::text::clipped(p, text, medium(11.5), fg, max_w);
    let r = Rect::from_min_size(at, g.size() + vec2(16.0, 6.0));
    p.rect_filled(r, CornerRadius::same(255), fill);
    p.galley(pos2(r.left() + 8.0, r.center().y - g.size().y / 2.0), g, fg);
    r
}

// containers ---------------------------------------------------------------------------------------------------------------

/// A page heading with a line under it.
pub fn page_title(ui: &mut egui::Ui, title: &str, sub: Option<&str>) {
    ui.add_space(4.0);
    ui.label(job(title, Type::Title, tok().text1));
    if let Some(sub) = sub {
        ui.add_space(2.0);
        ui.label(rt(sub, Type::Caption, tok().text2));
    }
    ui.add_space(16.0);
}

/// A card: a raised surface (depth from tone on dark, a hairline edge on light).
pub fn card() -> egui::Frame {
    let t = tok();
    egui::Frame::new().fill(t.surface1).stroke(Stroke::new(1.0, t.card_edge)).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::same(if crate::ui::layout::compact() { 12 } else { 16 }))
}

/// A card as wide as the room it is in and never wider: a too-wide line inside is cut at the card's edge instead of
/// widening the card (and, through the page, every card after it). Same look as `card().show` with `set_width`.
pub fn card_fit<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        fit(ui, add)
    })
}

/// A page's cards in two columns (one under [`TWO_COLUMNS_FROM`]), laid out as they come: each card goes to the
/// shorter column (the left one on a tie), a [`Masonry::wide`] row spans both below everything so far. Cards are drawn
/// one at a time, so their closures may borrow the app mutably:
///
/// ```ignore
/// let mut m = Masonry::begin(ui, "git");
/// m.card(ui, |ui| accounts(app, ui));
/// m.wide(ui, |ui| table(app, ui));
/// m.end(ui);
/// ```
///
/// In one column it is today's stack: each card under the last, [`CARD_GAP`] apart. Never inside a card.
pub struct Masonry {
    id: Id,
    left: f32,
    top: f32,
    width: f32,
    col_w: f32,
    cols: usize,
    /// Each column's next free y.
    y: [f32; 2],
    n: usize,
}

impl Masonry {
    pub fn begin(ui: &mut egui::Ui, id: &str) -> Masonry {
        let width = ui.available_width().max(0.0);
        let cols = if width >= TWO_COLUMNS_FROM { 2 } else { 1 };
        let col_w = if cols == 2 { ((width - CARD_GAP) / 2.0).floor() } else { width };
        let at = ui.cursor().min;
        Masonry { id: ui.scope_id().with(("masonry", id)), left: at.x, top: at.y, width, col_w, cols, y: [at.y; 2], n: 0 }
    }

    /// 1 or 2.
    pub fn columns(&self) -> usize {
        self.cols
    }

    /// Runs `add` in a child at `rect`'s top (its height is open) and answers its result and height.
    fn place<R>(&mut self, ui: &mut egui::Ui, rect: Rect, add: impl FnOnce(&mut egui::Ui) -> R) -> (R, f32) {
        self.n += 1;
        let mut child = ui.new_child(egui::UiBuilder::new().id_salt(self.id.with(self.n)).max_rect(rect).layout(egui::Layout::top_down(egui::Align::Min)));
        let r = add(&mut child);
        (r, (child.min_rect().bottom() - rect.top()).max(0.0))
    }

    /// A card ([`card_fit`]) in the shorter column.
    pub fn card<R>(&mut self, ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        self.item(ui, |ui| card_fit(ui, add).inner)
    }

    /// Something that draws its own card (a page's `…_card` function) in the shorter column.
    pub fn item<R>(&mut self, ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        let c = usize::from(self.cols == 2 && self.y[1] + 0.5 < self.y[0]);
        let x = self.left + c as f32 * (self.col_w + CARD_GAP);
        let rect = Rect::from_min_size(pos2(x, self.y[c]), vec2(self.col_w, f32::INFINITY));
        let (r, h) = self.place(ui, rect, add);
        if h > 0.0 {
            self.y[c] += h + CARD_GAP;
        }
        if self.cols == 1 {
            self.y[1] = self.y[0];
        }
        r
    }

    /// A row as wide as both columns, below everything so far (section headings, tables, logs, graphs). Draws its own
    /// frame if it wants one (`card_fit` inside for a wide card).
    pub fn wide<R>(&mut self, ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        let y = self.y[0].max(self.y[1]);
        let rect = Rect::from_min_size(pos2(self.left, y), vec2(self.width, f32::INFINITY));
        let (r, h) = self.place(ui, rect, add);
        let next = if h > 0.0 { y + h + CARD_GAP } else { y };
        self.y = [next; 2];
        r
    }

    /// A wide card.
    pub fn wide_card<R>(&mut self, ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        self.wide(ui, |ui| card_fit(ui, add).inner)
    }

    /// Takes the room the columns used from the parent (the scroll area learns the page's height here).
    pub fn end(self, ui: &mut egui::Ui) {
        let bottom = (self.y[0].max(self.y[1]) - CARD_GAP).max(self.top);
        ui.advance_cursor_after_rect(Rect::from_min_max(pos2(self.left, self.top), pos2(self.left + self.width, bottom)));
    }
}

/// The widest a page gets (logs excepted): past it the page stays left-aligned and the rest of the window is empty.
pub const PAGE_MAX: f32 = 1680.0;
/// Room right of a page's content kept free for its scroll bar (6 px bar, its margins, and air): the bar never sits
/// over a card.
pub const SCROLL_GUTTER: f32 = 16.0;
/// The space between two cards, down a column and between the columns.
pub const CARD_GAP: f32 = 20.0;
/// From this content width up, card pages lay their cards out in two columns ([`Masonry`]).
pub const TWO_COLUMNS_FROM: f32 = 980.0;

fn scroll_edge_id() -> Id {
    Id::unique("forge-page-scroll-edge")
}

/// Where a page's scroll area ends on the right this frame (the content area's right edge, set by the app before the
/// page runs). The page itself is narrower by at least [`SCROLL_GUTTER`].
pub fn set_scroll_edge(ctx: &egui::Context, right: f32) {
    ctx.data_mut(|d| d.insert_temp(scroll_edge_id(), right));
}

/// A page's vertical scroll area whose content is laid out to the page's width and can never grow past it (in egui
/// a vertical scroll area widens to its widest child, which pushes its scroll bar and every card off the window). The
/// area itself reaches the content area's right edge ([`set_scroll_edge`]): its bar sits there in a gutter, never
/// over the cards. A page that fits shows no bar.
pub fn page_scroll<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let w = ui.available_width().max(0.0);
    let at = ui.cursor().min;
    let edge = ui.ctx().data(|d| d.get_temp::<f32>(scroll_edge_id())).unwrap_or(at.x + w + SCROLL_GUTTER).max(at.x + w + SCROLL_GUTTER);
    let outer = Rect::from_min_max(at, pos2(edge, ui.max_rect().bottom().max(at.y)));
    ui.scope_builder(egui::UiBuilder::new().max_rect(outer).layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
        // A page that scrolls shows a faint thumb in its gutter even before the pointer comes near.
        ui.spacing_mut().scroll.dormant_handle_opacity = 0.45;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| fit_w(ui, w, add)).inner
    })
    .inner
}

/// Lays `add` out in the width available here and takes no more than that from the parent. A child that is still too
/// wide is clipped at the edge (and noted by the overflow guard) instead of growing the parent: in egui a too-wide
/// child also widens the parent's room for every sibling after it.
pub fn fit<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let w = ui.available_width();
    fit_w(ui, w, add)
}

/// [`fit`] in `w` px (at most what is available).
fn fit_w<R>(ui: &mut egui::Ui, w: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let w = w.min(ui.available_width()).max(0.0);
    let room = egui::Rect::from_min_size(ui.cursor().min, vec2(w, ui.available_height().max(0.0)));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(room).layout(*ui.layout()));
    // A few px of slack so focus rings and shadows at the edge are not shaved off.
    let clip = ui.clip_rect();
    child.set_clip_rect(egui::Rect::from_x_y_ranges(clip.x_range().intersection(egui::Rangef::new(room.left() - 6.0, room.right() + 6.0)), clip.y_range()));
    let r = add(&mut child);
    let used = child.min_rect();
    overflow::check(used.width(), w);
    ui.advance_cursor_after_rect(egui::Rect::from_min_size(used.min, vec2(used.width().min(w), used.height())));
    r
}

/// The overflow guard: layout that came out wider than the room it was given. Debug builds with `FORGE_OVERFLOW=1`
/// print each one (page, widths) once; the driver prints the total at the end (`drive: overflow N`).
pub mod overflow {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNT: AtomicUsize = AtomicUsize::new(0);
    static PAGE: Mutex<String> = Mutex::new(String::new());
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn on() -> bool {
        cfg!(debug_assertions) && std::env::var_os("FORGE_OVERFLOW").is_some()
    }

    /// True (and noted) when `used` is wider than `room` by more than half a pixel.
    pub fn check(used: f32, room: f32) -> bool {
        let over = used > room + 0.5;
        if over && on() {
            let page = PAGE.lock().map(|p| p.clone()).unwrap_or_default();
            let line = format!("{page}: {used:.0} px of {room:.0}");
            if let Ok(mut seen) = SEEN.lock()
                && !seen.contains(&line)
            {
                COUNT.fetch_add(1, Ordering::Relaxed);
                eprintln!("overflow: {line}");
                seen.push(line);
            }
        }
        over
    }

}

/// The frame of a modal (and the palette): raised, rounded, a lit edge.
pub fn modal_frame() -> egui::Frame {
    let t = tok();
    egui::Frame::new().fill(t.surface2).corner_radius(CornerRadius::same(16)).stroke(Stroke::new(1.0, t.edge)).shadow(t.e3.key).inner_margin(egui::Margin::same(24))
}

/// A tinted callout box (tips, warnings): soft fill and a thin line in the tone.
pub fn callout(tone: Tone) -> egui::Frame {
    let t = tok();
    let c = match tone {
        Tone::Ok => t.ok,
        Tone::Warn => t.warn,
        Tone::Bad => t.bad,
        Tone::Neutral => t.text3,
        Tone::Accent => t.accent,
    };
    egui::Frame::new().fill(alpha(c, t.soft_alpha * 0.8)).stroke(Stroke::new(1.0, alpha(c, 0.4))).corner_radius(CornerRadius::same(10)).inner_margin(egui::Margin::same(12))
}

/// A heading the page should scroll to (Search everywhere's Settings results), and since when: a heading that never
/// shows (a package not installed) stops being waited for after a moment.
static JUMP: std::sync::Mutex<Option<(String, Instant)>> = std::sync::Mutex::new(None);

/// Scroll to the heading with this title when it is next drawn.
pub fn jump_to(title: &str) {
    *JUMP.lock().unwrap_or_else(|e| e.into_inner()) = Some((title.to_string(), Instant::now()));
}

/// A heading was drawn: scroll it to the top when it is the one asked for.
pub fn jump_check(r: &Response, title: &str) {
    let mut g = JUMP.lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        Some((t, _)) if t == title => {
            r.scroll_to_me(Some(egui::Align::TOP));
            *g = None;
        }
        Some((_, at)) if at.elapsed() > Duration::from_secs(2) => *g = None,
        _ => {}
    }
}

/// A section heading inside a page.
pub fn section(ui: &mut egui::Ui, title: &str, sub: Option<&str>) {
    let r = ui.label(rt(title, Type::Heading, tok().text1));
    jump_check(&r, title);
    if let Some(sub) = sub {
        ui.add_space(1.0);
        ui.label(rt(sub, Type::Caption, tok().text2));
    }
    ui.add_space(8.0);
}

pub struct Row {
    pub rect: Rect,
    pub resp: Response,
    pub hover: f32,
}

/// A borderless list row: transparent at rest, a soft fill on hover, accent tint and a left bar when selected.
pub fn list_row(ui: &mut egui::Ui, id: Id, height: f32, selected: bool, tint: Option<Color32>) -> Row {
    let t = tok();
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let resp = ui.interact(rect, id, Sense::click());
    // container_hovered, not hovered: a button inside the row takes `hovered` from it, and a row's actions only exist
    // while it's hovered, so they'd vanish under the pointer and come back, forever.
    let hover = motion::anim(ui.ctx(), id.with("h"), resp.container_hovered(), motion::FAST);
    let sel = motion::anim(ui.ctx(), id.with("s"), selected, motion::BASE);
    let p = ui.painter();
    if let Some(c) = tint {
        p.rect_filled(rect, CornerRadius::same(8), c);
    }
    if hover > 0.0 {
        p.rect_filled(rect, CornerRadius::same(8), t.surface1.gamma_multiply(hover));
    }
    if sel > 0.0 {
        p.rect_filled(rect, CornerRadius::same(8), t.accent_soft.gamma_multiply(sel));
        let bar = Rect::from_center_size(pos2(rect.left() + 3.0, rect.center().y), vec2(2.0, (height - 20.0) * sel));
        p.rect_filled(bar, CornerRadius::same(1), t.accent);
    }
    Row { rect, resp: resp.on_hover_cursor(CursorIcon::PointingHand), hover }
}

pub fn note(ui: &mut egui::Ui, text: &str, color: Color32) {
    // The text wraps inside the room left (long engine sentences and paths included) and the bar grows with it, up to
    // `LONG_TEXT_LINES` lines; past that "Show all" opens the rest (a whole install log doesn't fill the dialog).
    let w = (ui.available_width() - 10.0).max(60.0);
    let t = tok();
    let id = egui::Id::unique(("note-all", text));
    let r = ui
        .horizontal_top(|ui| {
            ui.add_space(7.0);
            ui.scope(|ui| {
                ui.set_max_width(w);
                ui.vertical(|ui| {
                    let all = ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
                    let g = capped_text(ui.ctx(), text, regular(13.5), if color == t.text2 { t.text2 } else { t.text1 }, w, !all);
                    let cut = g.elided;
                    ui.add(egui::Label::new(g));
                    if (cut || all) && show_all_toggle(ui, all).clicked() {
                        ui.ctx().data_mut(|d| d.insert_temp(id, !all));
                    }
                });
            })
            .response
            .rect
        })
        .inner;
    ui.painter().rect_filled(Rect::from_min_size(pos2(r.left() - 7.0, r.top()), vec2(3.0, r.height().max(18.0))), CornerRadius::same(2), color.gamma_multiply(0.8));
}

/// How many lines a long note or toast shows before "Show all".
pub const LONG_TEXT_LINES: usize = 6;

/// `text` laid out at `width`; `capped`: at most `LONG_TEXT_LINES` lines, ending in "…" (`elided` says it was cut).
pub fn capped_text(ctx: &egui::Context, text: &str, font: FontId, color: Color32, width: f32, capped: bool) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple(text.to_string(), font, color, width);
    if capped {
        job.wrap.max_rows = LONG_TEXT_LINES;
        job.wrap.overflow_character = Some('…');
    }
    ctx.fonts_mut(|f| f.layout_job(job))
}

/// "Show all" / "Show less" under a cut text: a small link.
pub fn show_all_toggle(ui: &mut egui::Ui, all: bool) -> egui::Response {
    let t = tok();
    let r = ui.add(egui::Label::new(RichText::new(if all { "Show less" } else { "Show all" }).size(12.5).color(t.accent)).sense(Sense::click()));
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A placeholder block while something loads: a soft band sweeps across (Calm motion: still).
pub fn skeleton(ui: &mut egui::Ui, size: Vec2, radius: u8) {
    let (r, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, CornerRadius::same(radius), tok().surface1);
    if motion::reduced() {
        return;
    }
    motion::keep_loop();
    let t = (ui.input(|i| i.time) as f32 / motion::SHIMMER).fract();
    let x = r.left() - 120.0 + (r.width() + 240.0) * t;
    let band = Rect::from_min_max(pos2(x, r.top()), pos2(x + 120.0, r.bottom())).intersect(r);
    if band.width() > 0.0 {
        p.rect_filled(band, CornerRadius::same(radius), tok().shimmer);
    }
}

/// `n` skeleton rows of `height`.
pub fn skeleton_rows(ui: &mut egui::Ui, n: usize, height: f32) {
    for _ in 0..n {
        skeleton(ui, vec2(ui.available_width(), height - 8.0), 8);
        ui.add_space(8.0);
    }
}

/// A friendly "nothing here yet" block: icon tile, title, a line of help, and an optional button. True when clicked.
pub fn empty_state(ui: &mut egui::Ui, icon: Icon, title: &str, body: &str, button_label: Option<&str>) -> bool {
    let t = tok();
    let mut clicked = false;
    ui.add_space(40.0);
    // The text wraps to the pane it is in (a narrow one clipped it on both sides), 440 at most.
    let w = (ui.available_width() - 16.0).clamp(80.0, 440.0);
    ui.vertical_centered(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
        ui.painter().rect_filled(r, CornerRadius::same(14), t.surface3);
        icon(ui.painter(), r.shrink(14.0), t.accent);
        ui.add_space(14.0);
        for (text, ty, color, gap) in [(title, Type::Heading, t.text1, 4.0), (body, Type::Body, t.text2, 0.0)] {
            let mut j = job(text, ty, color);
            j.wrap.max_width = w;
            j.halign = egui::Align::Center;
            let g = ui.painter().layout_job(j);
            let (r, _) = ui.allocate_exact_size(vec2(w, g.size().y), Sense::hover());
            ui.painter().galley(pos2(r.center().x, r.top()), g, color);
            ui.add_space(gap);
        }
        if let Some(b) = button_label {
            ui.add_space(16.0);
            clicked = small_primary(ui, b).clicked();
        }
    });
    clicked
}

// motion pieces ------------------------------------------------------------------------------------------------------------

/// When the overlay `id` (modal, palette) opened: the first frame it showed, kept while it stays open.
pub fn opened_at(ctx: &egui::Context, id: Id) -> Instant {
    let key = id.with("opened-at");
    let nr = ctx.cumulative_pass_nr();
    let prev: Option<(u64, Instant)> = ctx.data(|d| d.get_temp(key));
    let at = match prev {
        Some((last, at)) if last + 3 >= nr => at,
        _ => Instant::now(),
    };
    ctx.data_mut(|d| d.insert_temp(key, (nr, at)));
    at
}

/// A modal or the palette coming in: it scales up from `pop` (0.96) and rises 8 px about its own center while it
/// fades in over SLOW. Returns the opacity for the panel. Calm: fade only; Off: none.
///
/// The frost wash is painted here, on its own layer under the modal (Order::Middle, not an area: painted over the page, under any modal) and never scaled (egui's own backdrop lives in
/// the modal's layer and would scale with it, leaving the window's edges bare): callers give the Modal a transparent
/// backdrop. The modal's area is only its panel (egui's backdrop is a child that doesn't grow it), so the scale is
/// about the panel's own center.
pub fn modal_motion(ctx: &egui::Context, id: Id, pop: f32) -> f32 {
    let opened = opened_at(ctx, id);
    let e = motion::fade(opened, motion::SLOW);
    // Middle: drawn after the pages (Background) and every Middle area, before Foreground (the modals).
    let frost = egui::LayerId::new(egui::Order::Middle, id.with("frost"));
    ctx.layer_painter(frost).rect_filled(ctx.content_rect(), 0.0, tok().frost.gamma_multiply(motion::out(e)));
    let layer = egui::LayerId::new(egui::Order::Foreground, id);
    if motion::reduced() || e >= 1.0 {
        if ctx.layer_transform_to_global(layer).is_some() {
            ctx.set_transform_layer(layer, egui::emath::TSTransform::IDENTITY);
        }
    } else {
        let k = motion::out_quint(e);
        let s = pop + (1.0 - pop) * k;
        let dy = 8.0 * (1.0 - k);
        let c = ctx.memory(|m| m.area_rect(id)).map(|r| r.center()).unwrap_or(ctx.content_rect().center());
        ctx.set_transform_layer(layer, egui::emath::TSTransform::new(c.to_vec2() * (1.0 - s) + vec2(0.0, dy), s));
    }
    motion::out(e)
}

/// A clickable card that lifts 2 px on hover with its shadow growing (e1 -> e2), and gives a little on press. Paints
/// shadow, fill and edge; returns the rect to paint the contents into.
pub fn lift_card(ui: &egui::Ui, rect: Rect, resp: &Response, radius: u8, fill: Color32) -> Rect {
    let t = tok();
    let h = motion::anim(ui.ctx(), resp.id.with("lift"), resp.hovered(), motion::FAST);
    let down = motion::anim(ui.ctx(), resp.id.with("lift-p"), resp.is_pointer_button_down_on(), motion::FAST);
    let moving = !motion::reduced();
    let mut r = if moving { rect.translate(vec2(0.0, -motion::LIFT * h * (1.0 - down))) } else { rect };
    if moving && down > 0.0 {
        r = Rect::from_center_size(r.center(), r.size() * (1.0 - 0.01 * down));
    }
    let p = ui.painter();
    paint_shadow(p, r, radius, t.e1.lerp(&t.e2, h));
    p.rect_filled(r, CornerRadius::same(radius), mix(fill, lift(fill, 0.03), h));
    let edge = t.card_edge.gamma_multiply(1.0 + h);
    if edge.a() > 0 {
        p.rect_stroke(r, CornerRadius::same(radius), Stroke::new(1.0, edge), StrokeKind::Inside);
    }
    r
}

/// A count that ticks to its new value (LAZY, `out`) instead of jumping. Calm/Off: jumps.
pub fn count(ctx: &egui::Context, id: Id, value: i64) -> i64 {
    motion::tween(ctx, id, value as f32, motion::LAZY, motion::out).round() as i64
}

// appearance pickers -------------------------------------------------------------------------------------------------------

/// A painted mini window of `theme` with `accent`: background, sidebar strip, title bar, two rows with status dots and
/// an accent pill. Drawn from that theme's own tokens, not the ones on screen.
fn mini_window(p: &Painter, r: Rect, theme: ThemeId, accent: Accent) {
    let k = build(theme, accent);
    p.rect_filled(r, CornerRadius::same(8), k.bg);
    let side = Rect::from_min_max(r.min, pos2(r.left() + 24.0, r.bottom()));
    p.rect_filled(side, CornerRadius { nw: 8, sw: 8, ne: 0, se: 0 }, k.sidebar);
    for (i, w) in [12.0, 10.0, 12.0].iter().enumerate() {
        let y = r.top() + 14.0 + i as f32 * 9.0;
        p.rect_filled(Rect::from_min_size(pos2(side.left() + 6.0, y), vec2(*w, 3.0)), CornerRadius::same(2), if i == 0 { k.accent } else { k.text3 });
    }
    let body = Rect::from_min_max(pos2(side.right() + 8.0, r.top() + 8.0), r.max - vec2(8.0, 8.0));
    p.rect_filled(Rect::from_min_size(body.min, vec2(body.width() * 0.5, 5.0)), CornerRadius::same(2), k.text1);
    for i in 0..2 {
        let row = Rect::from_min_size(pos2(body.left(), body.top() + 13.0 + i as f32 * 17.0), vec2(body.width(), 13.0));
        p.rect_filled(row, CornerRadius::same(3), k.surface1);
        if k.card_edge.a() > 0 {
            p.rect_stroke(row, CornerRadius::same(3), Stroke::new(1.0, k.card_edge), StrokeKind::Inside);
        }
        p.circle_filled(pos2(row.left() + 6.0, row.center().y), 2.5, if i == 0 { k.ok } else { k.text3 });
        p.rect_filled(Rect::from_min_size(pos2(row.left() + 13.0, row.center().y - 1.5), vec2(row.width() * 0.4, 3.0)), CornerRadius::same(2), k.text2);
        if i == 0 {
            let pill = Rect::from_min_size(pos2(row.right() - 20.0, row.center().y - 3.5), vec2(16.0, 7.0));
            p.rect_filled(pill, CornerRadius::same(4), k.accent);
        }
    }
}

/// A theme tile for Settings > Appearance: the mini window, its name under it, a ring and a check when picked.
pub fn theme_tile(ui: &mut egui::Ui, ctx: &egui::Context, c: Choice, selected: bool) -> Response {
    let t = tok();
    let (_, accent) = choice();
    let (outer, resp) = ui.allocate_exact_size(vec2(112.0, 72.0 + 24.0), Sense::click());
    let tile = Rect::from_min_size(outer.min, vec2(112.0, 72.0));
    let r = lift_card(ui, tile, &resp, 10, t.surface1);
    let p = ui.painter();
    let inner = r.shrink(4.0);
    match c {
        Choice::Fixed(th) => mini_window(p, inner, th, accent),
        Choice::System => {
            let mid = inner.center().x;
            mini_window(&p.with_clip_rect(Rect::from_min_max(inner.min, pos2(mid, inner.bottom()))), inner, ThemeId::Dark, accent);
            mini_window(&p.with_clip_rect(Rect::from_min_max(pos2(mid, inner.top()), inner.max)), inner, ThemeId::Light, accent);
            p.line_segment([pos2(mid, inner.top()), pos2(mid, inner.bottom())], Stroke::new(1.0, t.hairline_strong));
        }
    }
    let s = motion::anim(ctx, resp.id.with("sel"), selected, motion::BASE);
    if s > 0.0 {
        p.rect_stroke(r.expand(3.0), CornerRadius::same(13), Stroke::new(2.0, t.focus.gamma_multiply(s)), StrokeKind::Inside);
        let c0 = pos2(r.right() - 2.0, r.top() + 2.0);
        p.circle_filled(c0, 9.0 * motion::back(s), t.accent);
        check(p, c0, 9.0 * 0.5, t.on_accent, s, 1.8);
    }
    let h = motion::anim(ctx, resp.id.with("h"), resp.hovered(), motion::FAST);
    let label = c.label();
    p.text(pos2(tile.center().x, tile.bottom() + 13.0), Align2::CENTER_CENTER, label, medium(12.5), if selected { t.text1 } else { mix(t.text2, t.text1, h) });
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// One accent swatch: a 24 px circle; picked = a ring in text1 with a gap and a check.
pub fn accent_swatch(ui: &mut egui::Ui, a: Accent, selected: bool) -> Response {
    let t = tok();
    let (r, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    let ctx = ui.ctx().clone();
    let h = motion::anim(&ctx, resp.id.with("h"), resp.hovered(), motion::FAST);
    let down = motion::anim(&ctx, resp.id.with("p"), resp.is_pointer_button_down_on(), 0.06);
    let scale = if motion::reduced() { 1.0 } else { 1.0 + 0.08 * h - 0.08 * down };
    let fam = family(current(Some(&ctx)));
    let col = a.swatch(fam);
    let p = ui.painter();
    let c = r.center();
    p.circle_filled(c, 12.0 * scale, col);
    let s = motion::anim(&ctx, resp.id.with("s"), selected, motion::BASE);
    if s > 0.0 {
        p.circle_stroke(c, 15.0, Stroke::new(2.0, t.text1.gamma_multiply(s)));
        let on = a.values(if fam == Family::Light { Family::Light } else { Family::Dark })[4];
        check(p, c, 5.5, on, s, 2.0);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(a.label())
}

// icons (16 px box, 1.5 px strokes) ----------------------------------------------------------------------------------------

fn s(c: Color32) -> Stroke {
    Stroke::new(1.5, c)
}

pub fn icon_folder(p: &Painter, r: Rect, c: Color32) {
    let r = r.shrink(r.width() * 0.06);
    let w = r.width();
    let top = r.top() + w * 0.18;
    p.add(PathShape::closed_line(
        vec![pos2(r.left(), r.top() + w * 0.06), pos2(r.left() + w * 0.36, r.top() + w * 0.06), pos2(r.left() + w * 0.48, top), pos2(r.right(), top), pos2(r.right(), r.bottom() - w * 0.06), pos2(r.left(), r.bottom() - w * 0.06)],
        s(c),
    ));
}

/// A play triangle (Start).
pub fn icon_play(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let cc = r.center() + vec2(w * 0.05, 0.0);
    p.add(PathShape::convex_polygon(vec![cc + vec2(-w * 0.26, -w * 0.32), cc + vec2(w * 0.3, 0.0), cc + vec2(-w * 0.26, w * 0.32)], Color32::TRANSPARENT, s(c)));
}

pub fn icon_db(p: &Painter, r: Rect, c: Color32) {
    let w = r.width() * 0.38;
    let st = s(c);
    for k in 0..3 {
        let y = r.top() + r.height() * (0.2 + 0.3 * k as f32);
        let pts: Vec<Pos2> = (0..=20)
            .map(|i| {
                let a = TAU * i as f32 / 20.0;
                pos2(r.center().x + a.cos() * w, y + a.sin() * r.height() * 0.1)
            })
            .collect();
        if k == 0 {
            p.add(PathShape::closed_line(pts, st));
        } else {
            p.add(PathShape::line(pts.into_iter().take(11).collect(), st));
        }
    }
    p.line_segment([pos2(r.center().x - w, r.top() + r.height() * 0.2), pos2(r.center().x - w, r.top() + r.height() * 0.8)], st);
    p.line_segment([pos2(r.center().x + w, r.top() + r.height() * 0.2), pos2(r.center().x + w, r.top() + r.height() * 0.8)], st);
}

pub fn icon_grid(p: &Painter, r: Rect, c: Color32) {
    let g = r.width() * 0.16;
    let h = (r.width() - g) / 2.0;
    for (x, y) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        p.rect_stroke(Rect::from_min_size(r.min + vec2(x * (h + g), y * (h + g)), vec2(h, h)), CornerRadius::same(2), s(c), StrokeKind::Inside);
    }
}

pub fn icon_gear(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    for k in 0..8 {
        let a = k as f32 / 8.0 * TAU;
        let d = vec2(a.cos(), a.sin());
        p.line_segment([ctr + d * r.width() * 0.3, ctr + d * r.width() * 0.46], Stroke::new(2.0, c));
    }
    p.circle_stroke(ctr, r.width() * 0.3, s(c));
    p.circle_stroke(ctr, r.width() * 0.11, s(c));
}

pub fn icon_branch(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let a = r.min + vec2(w * 0.3, w * 0.15);
    let b = r.min + vec2(w * 0.3, w * 0.85);
    let d = r.min + vec2(w * 0.72, w * 0.35);
    p.line_segment([a, b], s(c));
    p.add(PathShape::line(vec![d + vec2(0.0, w * 0.1), d + vec2(0.0, w * 0.25), b + vec2(0.0, -w * 0.3)], s(c)));
    for q in [a, b, d] {
        p.circle_filled(q, w * 0.11, c);
    }
}

pub fn icon_globe(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    let rad = r.width() * 0.45;
    p.circle_stroke(ctr, rad, s(c));
    p.line_segment([ctr - vec2(rad, 0.0), ctr + vec2(rad, 0.0)], s(c));
    let pts: Vec<Pos2> = (0..=16)
        .map(|k| {
            let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * k as f32 / 16.0;
            ctr + vec2(a.cos() * rad * 0.45, a.sin() * rad)
        })
        .collect();
    p.add(PathShape::line(pts.clone(), s(c)));
    p.add(PathShape::line(pts.iter().map(|q| pos2(2.0 * ctr.x - q.x, q.y)).collect(), s(c)));
}

pub fn icon_key(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let ctr = r.min + vec2(w * 0.32, w * 0.5);
    p.circle_stroke(ctr, w * 0.2, s(c));
    p.line_segment([ctr + vec2(w * 0.2, 0.0), r.min + vec2(w * 0.92, w * 0.5)], s(c));
    p.line_segment([r.min + vec2(w * 0.78, w * 0.5), r.min + vec2(w * 0.78, w * 0.68)], s(c));
    p.line_segment([r.min + vec2(w * 0.66, w * 0.5), r.min + vec2(w * 0.66, w * 0.64)], s(c));
}

pub fn icon_search(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let ctr = r.min + vec2(w * 0.43, w * 0.43);
    p.circle_stroke(ctr, w * 0.3, s(c));
    p.line_segment([ctr + vec2(w * 0.22, w * 0.22), r.min + vec2(w * 0.92, w * 0.92)], Stroke::new(1.7, c));
}

pub fn icon_plus(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    let k = r.width() * 0.36;
    p.line_segment([ctr - vec2(k, 0.0), ctr + vec2(k, 0.0)], Stroke::new(1.7, c));
    p.line_segment([ctr - vec2(0.0, k), ctr + vec2(0.0, k)], Stroke::new(1.7, c));
}

/// A chevron pointing down.
pub fn icon_chevron(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    let k = r.width() * 0.3;
    p.add(PathShape::line(vec![ctr + vec2(-k, -k * 0.5), ctr + vec2(0.0, k * 0.5), ctr + vec2(k, -k * 0.5)], s(c)));
}

pub fn icon_external(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let b = Rect::from_min_max(r.min + vec2(w * 0.1, w * 0.22), r.max - vec2(w * 0.22, w * 0.1));
    p.add(PathShape::line(vec![pos2(b.left() + w * 0.32, b.top()), b.left_top(), b.left_bottom(), b.right_bottom(), pos2(b.right(), b.bottom() - w * 0.32)], s(c)));
    let tip = pos2(r.right() - w * 0.08, r.top() + w * 0.08);
    p.line_segment([tip, pos2(r.center().x, r.center().y)], s(c));
    p.add(PathShape::line(vec![tip - vec2(w * 0.32, 0.0), tip, tip + vec2(0.0, w * 0.32)], s(c)));
}

pub fn icon_stop(p: &Painter, r: Rect, c: Color32) {
    p.rect_stroke(r.shrink(r.width() * 0.2), CornerRadius::same(2), s(c), StrokeKind::Inside);
}

pub fn icon_restart(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    let rad = r.width() * 0.36;
    let pts: Vec<Pos2> = (0..=20)
        .map(|k| {
            let a = -1.2 + 5.0 * k as f32 / 20.0;
            ctr + vec2(a.cos(), a.sin()) * rad
        })
        .collect();
    let end = *pts.last().unwrap();
    p.add(PathShape::line(pts, s(c)));
    let head = ctr + vec2((-1.2f32).cos(), (-1.2f32).sin()) * rad;
    p.add(PathShape::line(vec![head + vec2(-r.width() * 0.22, -r.width() * 0.04), head, head + vec2(-r.width() * 0.04, r.width() * 0.2)], s(c)));
    let _ = end;
}

/// A four-point spark: "an agent does this".
pub fn icon_sparkle(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center() + vec2(-r.width() * 0.06, r.width() * 0.04);
    let big = r.width() * 0.42;
    let k = big * 0.26;
    p.add(Shape::convex_polygon(vec![ctr + vec2(0.0, -big), ctr + vec2(k, -k), ctr + vec2(big, 0.0), ctr + vec2(k, k), ctr + vec2(0.0, big), ctr + vec2(-k, k), ctr + vec2(-big, 0.0), ctr + vec2(-k, -k)], c, Stroke::NONE));
    let small = pos2(r.right() - r.width() * 0.14, r.top() + r.width() * 0.16);
    let q = r.width() * 0.14;
    let m = q * 0.3;
    p.add(Shape::convex_polygon(vec![small + vec2(0.0, -q), small + vec2(m, -m), small + vec2(q, 0.0), small + vec2(m, m), small + vec2(0.0, q), small + vec2(-m, m), small + vec2(-q, 0.0), small + vec2(-m, -m)], c, Stroke::NONE));
}

/// Two chain links (a link to another file).
pub fn icon_link(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    for k in [-1.0f32, 1.0] {
        let a = Rect::from_center_size(r.center() + vec2(w * 0.16 * k, 0.0), vec2(w * 0.56, w * 0.34));
        p.rect_stroke(a, CornerRadius::same((w * 0.17) as u8), s(c), StrokeKind::Inside);
    }
}

pub fn icon_alert(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    p.circle_stroke(ctr, r.width() * 0.44, s(c));
    p.line_segment([ctr + vec2(0.0, -r.width() * 0.22), ctr + vec2(0.0, r.width() * 0.06)], Stroke::new(1.8, c));
    p.circle_filled(ctr + vec2(0.0, r.width() * 0.22), 1.2, c);
}

pub fn icon_check(p: &Painter, r: Rect, c: Color32) {
    check(p, r.center(), r.width() * 0.4, c, 1.0, 1.8);
}

pub fn icon_x(p: &Painter, r: Rect, c: Color32) {
    let ctr = r.center();
    let k = r.width() * 0.26;
    p.line_segment([ctr + vec2(-k, -k), ctr + vec2(k, k)], s(c));
    p.line_segment([ctr + vec2(k, -k), ctr + vec2(-k, k)], s(c));
}

/// Three bars rising from a base line (Insights).
pub fn icon_chart(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let base = r.bottom() - w * 0.1;
    p.line_segment([pos2(r.left() + w * 0.06, base), pos2(r.right() - w * 0.06, base)], s(c));
    for (k, h) in [(0.0f32, 0.36f32), (1.0, 0.68), (2.0, 0.5)] {
        let x = r.left() + w * (0.24 + 0.26 * k);
        p.line_segment([pos2(x, base - w * 0.1), pos2(x, base - w * (0.1 + h))], Stroke::new(2.4, c));
    }
}

/// Two checkouts of one repo, one behind the other (Worktrees).
pub fn icon_worktrees(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let back = Rect::from_min_size(r.min + vec2(w * 0.3, w * 0.08), vec2(w * 0.62, w * 0.56));
    let front = Rect::from_min_size(r.min + vec2(w * 0.08, w * 0.36), vec2(w * 0.62, w * 0.56));
    p.add(PathShape::line(vec![pos2(back.left(), front.top()), back.left_top(), back.right_top(), back.right_bottom(), pos2(front.right(), back.bottom())], s(c)));
    p.rect_stroke(front, CornerRadius::same(2), s(c), StrokeKind::Inside);
    p.circle_filled(front.center(), w * 0.08, c);
}

/// A shield (Security).
pub fn icon_shield(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let (l, rr, t, b, mx) = (r.left() + w * 0.16, r.right() - w * 0.16, r.top() + w * 0.06, r.bottom() - w * 0.04, r.center().x);
    let mut pts = vec![pos2(mx, t), pos2(rr, t + w * 0.16), pos2(rr, t + w * 0.46)];
    pts.extend((1..8).map(|k| {
        let f = k as f32 / 8.0;
        pos2(rr + (mx - rr) * f, t + w * 0.46 + (b - t - w * 0.46) * f.powf(0.7))
    }));
    pts.push(pos2(mx, b));
    pts.extend((1..8).map(|k| {
        let f = 1.0 - k as f32 / 8.0;
        pos2(l + (mx - l) * f, t + w * 0.46 + (b - t - w * 0.46) * f.powf(0.7))
    }));
    pts.extend([pos2(l, t + w * 0.46), pos2(l, t + w * 0.16)]);
    p.add(PathShape::closed_line(pts, s(c)));
    p.add(PathShape::line(vec![pos2(mx - w * 0.15, r.center().y + w * 0.02), pos2(mx - w * 0.03, r.center().y + w * 0.14), pos2(mx + w * 0.16, r.center().y - w * 0.1)], s(c)));
}

/// A bin with a lid (Cleanup).
pub fn icon_trash(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let top = r.top() + w * 0.26;
    p.line_segment([pos2(r.left() + w * 0.1, top), pos2(r.right() - w * 0.1, top)], s(c));
    p.add(PathShape::line(vec![pos2(r.left() + w * 0.36, top), pos2(r.left() + w * 0.38, r.top() + w * 0.08), pos2(r.right() - w * 0.38, r.top() + w * 0.08), pos2(r.right() - w * 0.36, top)], s(c)));
    p.add(PathShape::line(vec![pos2(r.left() + w * 0.2, top), pos2(r.left() + w * 0.26, r.bottom() - w * 0.04), pos2(r.right() - w * 0.26, r.bottom() - w * 0.04), pos2(r.right() - w * 0.2, top)], s(c)));
    for x in [0.42f32, 0.58] {
        p.line_segment([pos2(r.left() + w * x, top + w * 0.16), pos2(r.left() + w * x, r.bottom() - w * 0.2)], s(c));
    }
}

/// Two people, one in front (Team).
pub fn icon_team(p: &Painter, r: Rect, c: Color32) {
    let w = r.width();
    let half = |ctr: Pos2, rad: f32| -> Vec<Pos2> {
        (0..=12)
            .map(|k| {
                let a = std::f32::consts::PI + std::f32::consts::PI * k as f32 / 12.0;
                ctr + vec2(a.cos() * rad, a.sin() * rad * 0.9)
            })
            .collect()
    };
    // Behind, right: head and the visible part of the shoulders.
    let back = r.min + vec2(w * 0.68, w * 0.3);
    p.circle_stroke(back, w * 0.13, s(c));
    let mut sh = half(back + vec2(0.0, w * 0.5), w * 0.24);
    sh.retain(|q| q.x > r.left() + w * 0.6);
    p.add(PathShape::line(sh, s(c)));
    // In front, left.
    let front = r.min + vec2(w * 0.36, w * 0.36);
    p.circle_stroke(front, w * 0.16, s(c));
    let mut pts = half(front + vec2(0.0, w * 0.6), w * 0.3);
    pts.push(pts[0]);
    p.add(PathShape::line(pts, s(c)));
}

/// The icon for a page, by its label.
pub fn page_icon(label: &str) -> Icon {
    match label {
        "Projects" => icon_grid,
        "Databases" => icon_db,
        "Sharing" => icon_globe,
        "Settings" => icon_gear,
        "Git" => icon_branch,
        "Insights" => icon_chart,
        "Worktrees" => icon_worktrees,
        "Security" => icon_shield,
        "Cleanup" => icon_trash,
        "Team" => icon_team,
        _ => icon_play,
    }
}

/// A sidebar row: icon, label, an optional count. Active: filled, accent icon (the app draws one sliding bar).
pub fn nav_item(ui: &mut egui::Ui, label: &str, active: bool, badge_text: Option<(&str, Tone)>) -> Response {
    let t = tok();
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let h = motion::anim(ui.ctx(), resp.id.with("h"), resp.hovered(), motion::FAST);
    let a = motion::anim(ui.ctx(), resp.id.with("a"), active, motion::BASE);
    let p = ui.painter();
    p.rect_filled(r, CornerRadius::same(8), mix(t.hover.gamma_multiply(1.4 * h), t.nav_on, a));
    if a > 0.0 && t.card_edge.a() > 0 {
        p.rect_stroke(r, CornerRadius::same(8), Stroke::new(1.0, t.card_edge.gamma_multiply(a)), StrokeKind::Inside);
    }
    let col = mix(mix(t.text2, t.text1, h), t.text1, a);
    let ic = Rect::from_center_size(pos2(r.left() + 20.0, r.center().y), vec2(16.0, 16.0));
    page_icon(label)(p, ic, mix(mix(t.text3, t.text2, h), t.accent, a));
    let room = r.width() - 46.0 - badge_text.map_or(0.0, |(b, _)| b.chars().count() as f32 * 7.0 + 24.0);
    let g = crate::ui::text::clipped(p, label, medium(13.5), col, room);
    p.galley(pos2(r.left() + 38.0, r.center().y - g.size().y / 2.0), g, col);
    if let Some((b, tone)) = badge_text {
        let (fill, fg) = tone_colors(tone);
        let g = p.layout_no_wrap(b.to_string(), medium(11.0), fg);
        let br = Rect::from_min_size(pos2(r.right() - g.size().x - 20.0, r.center().y - 9.0), vec2(g.size().x + 12.0, 18.0));
        p.rect_filled(br, CornerRadius::same(9), fill);
        p.galley(pos2(br.left() + 6.0, br.center().y - g.size().y / 2.0), g, fg);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Once at startup: fonts, spacing and text styles. egui's own theme stays Dark for good; the colors come from
/// [`apply_visuals`] (our blended tokens written into the Dark slot), so egui never flips styles under us.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.options_mut(|o| o.theme_preference = egui::ThemePreference::Dark);
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.style_mut_of(theme, |s| {
            // Text isn't selectable: a label inside a clickable card would otherwise eat the click.
            s.interaction.selectable_labels = false;
            s.spacing.item_spacing = vec2(8.0, 8.0);
            s.spacing.button_padding = vec2(12.0, 7.0);
            s.spacing.interact_size.y = 32.0;
            s.spacing.menu_margin = egui::Margin::same(6);
            s.spacing.window_margin = egui::Margin::same(16);
            s.spacing.scroll.bar_width = 6.0;
            s.spacing.scroll.floating = true;
            use egui::TextStyle;
            s.text_styles.insert(TextStyle::Body, regular(14.0));
            s.text_styles.insert(TextStyle::Button, medium(13.5));
            s.text_styles.insert(TextStyle::Small, regular(12.0));
            s.text_styles.insert(TextStyle::Heading, semibold(22.0));
            s.text_styles.insert(TextStyle::Monospace, FontId::monospace(12.5));
        });
    }
    let (_, accent) = choice();
    apply_visuals(ctx, &build(current(Some(ctx)), accent), current(Some(ctx)).is_light());
}

/// The tokens into egui's visuals so stock widgets (menus, combo boxes, text fields, scroll bars) match. Cheap: runs
/// only while a theme switch fades and once when it lands.
pub fn apply_visuals(ctx: &egui::Context, t: &Tokens, light: bool) {
    let mut v = if light { egui::Visuals::light() } else { egui::Visuals::dark() };
    v.panel_fill = t.bg;
    v.window_fill = t.surface2;
    v.window_stroke = Stroke::new(1.0, if light { t.hairline_strong } else { t.edge });
    v.window_shadow = t.e3.key;
    v.popup_shadow = t.e2.key;
    v.window_corner_radius = CornerRadius::same(16);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = t.surface3;
    v.text_edit_bg_color = Some(t.surface3);
    v.faint_bg_color = t.surface1;
    v.code_bg_color = t.surface3;
    v.selection.bg_fill = t.selection;
    v.selection.stroke = Stroke::new(1.5, t.accent);
    v.hyperlink_color = t.accent_text;
    v.text_cursor.stroke = Stroke::new(2.0, t.accent);
    v.weak_text_color = Some(t.text3);
    v.override_text_color = None;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, t.hairline);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, t.text2);
    v.widgets.noninteractive.bg_fill = t.surface1;
    v.widgets.noninteractive.weak_bg_fill = t.surface1;
    v.widgets.inactive.bg_fill = t.surface3;
    v.widgets.inactive.weak_bg_fill = t.surface3;
    // Fields, radios, checkboxes and combo boxes need an edge: their fill alone is ~1.1:1 on a card. Thicker in
    // High contrast.
    let edge = Stroke::new(if current(Some(ctx)) == ThemeId::Contrast { 1.5 } else { 1.0 }, t.hairline_strong);
    v.widgets.inactive.bg_stroke = edge;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, t.text1);
    let lifted = |k: f32| if light { mix(t.surface3, Color32::BLACK, k * 0.6) } else { mix(t.surface3, Color32::WHITE, k) };
    let hover = lifted(0.05);
    v.widgets.hovered.bg_fill = hover;
    v.widgets.hovered.weak_bg_fill = hover;
    v.widgets.hovered.bg_stroke = edge;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, t.text1);
    v.widgets.hovered.expansion = 0.0;
    let press = lifted(0.09);
    v.widgets.active.bg_fill = press;
    v.widgets.active.weak_bg_fill = press;
    v.widgets.active.bg_stroke = edge;
    v.widgets.active.fg_stroke = Stroke::new(1.0, t.text1);
    v.widgets.active.expansion = 0.0;
    v.widgets.open.bg_fill = hover;
    v.widgets.open.weak_bg_fill = hover;
    v.widgets.open.bg_stroke = edge;
    v.widgets.open.fg_stroke = Stroke::new(1.0, t.text1);
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = CornerRadius::same(8);
    }
    ctx.set_visuals_of(egui::Theme::Dark, v);
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn easings_land_where_they_should() {
        use motion::*;
        for f in [out, out_quint, in_out, back, linear] {
            assert!(f(0.0).abs() < 1e-5);
            assert!((f(1.0) - 1.0).abs() < 1e-5);
        }
        assert_eq!(spring(0.0), 0.0);
        assert!((spring(2.0) - 1.0).abs() < 0.01, "settles");
        let peak = (1..70).map(|k| spring(k as f32 / 100.0)).fold(0.0f32, f32::max);
        assert!(peak > 1.05 && peak < 1.2, "overshoots about 12 %: {peak}");
        assert!(back(0.7) > 1.0, "a pop overshoots before settling");
        assert!(in_out(0.25) < 0.25 && in_out(0.75) > 0.75);
    }

    /// Held by a test that changes the global motion level (tests run in parallel).
    pub static LEVEL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn progress_and_motion_levels() {
        let _one = LEVEL.lock().unwrap_or_else(|e| e.into_inner());
        let long_ago = Instant::now() - Duration::from_secs(3);
        assert_eq!(motion::progress(long_ago, 0.2), 1.0);
        let now = Instant::now();
        assert!(motion::progress(now, 10.0) < 0.5);
        assert!(motion::fade(now, 10.0) < 0.5);
        assert!(motion::theme_fade(now) < 0.5);
        motion::set_level(motion::Level::Calm);
        assert!(motion::reduced() && !motion::off());
        assert_eq!(motion::progress(now, 10.0), 1.0, "calm motion jumps to the end");
        assert!(motion::fade(Instant::now() - Duration::from_millis(90), 10.0) >= 1.0, "calm fades are short");
        motion::set_level(motion::Level::Off);
        assert!(motion::off());
        assert_eq!(motion::fade(now, 10.0), 1.0, "off: no fades");
        assert_eq!(motion::theme_fade(now), 1.0, "off: the theme switches at once");
        motion::set_level(motion::Level::Full);
        assert!(!motion::reduced());
        assert_eq!(motion::Level::parse(" Calm"), Some(motion::Level::Calm));
        assert_eq!(motion::Level::parse("reduced"), Some(motion::Level::Calm));
        assert_eq!(motion::Level::parse("loud"), None);
    }

    #[test]
    fn tones_follow_state() {
        let t = tok();
        assert_eq!(tone_of("running"), t.ok);
        assert_eq!(tone_of("starting"), t.warn);
        assert_eq!(tone_of("crashed"), t.bad);
        assert_eq!(tone_of("stopped"), t.text3);
        assert_eq!(soft_of("stopped"), Color32::TRANSPARENT);
        assert_eq!(mix(Color32::BLACK, Color32::WHITE, 1.0), Color32::WHITE);
    }

    /// WCAG relative luminance (0 black .. 1 white).
    fn luminance(c: Color32) -> f32 {
        let [r, g, b, _] = c.to_srgba_unmultiplied();
        let f = |v: u8| {
            let x = v as f32 / 255.0;
            if x <= 0.03928 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)
    }

    /// WCAG contrast ratio of two colors (1..21).
    fn contrast(a: Color32, b: Color32) -> f32 {
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    fn over(top: Color32, under: Color32) -> Color32 {
        let [r, g, b, a] = top.to_srgba_unmultiplied();
        let k = a as f32 / 255.0;
        let [ur, ug, ub, _] = under.to_srgba_unmultiplied();
        let m = |x: u8, y: u8| (x as f32 * k + y as f32 * (1.0 - k)).round() as u8;
        Color32::from_rgb(m(r, ur), m(g, ug), m(b, ub))
    }

    /// WCAG contrast of every text token on the surfaces it is used on, in every theme and accent.
    #[test]
    fn every_theme_and_accent_reads() {
        let mut fails = vec![];
        for th in ThemeId::ALL {
            for ac in Accent::ALL {
                let t = build(th, ac);
                let hc = th == ThemeId::Contrast;
                let min = if hc { 7.0 } else { 4.5 };
                let mut need = |what: &str, fg: Color32, bg: Color32, at_least: f32| {
                    let r = contrast(fg, bg);
                    if r < at_least {
                        fails.push(format!("{th:?}/{ac:?}: {what} {r:.2} < {at_least}"));
                    }
                };
                need("text1/bg", t.text1, t.bg, if hc { 15.0 } else { 12.0 });
                for (n, s) in [("bg", t.bg), ("sidebar", t.sidebar), ("s1", t.surface1), ("s2", t.surface2), ("s3", t.surface3)] {
                    need(&format!("text2/{n}"), t.text2, s, min);
                }
                // s3 too: placeholders and key caps sit on fields.
                for (n, s) in [("bg", t.bg), ("sidebar", t.sidebar), ("s1", t.surface1), ("s2", t.surface2), ("s3", t.surface3)] {
                    need(&format!("text3/{n}"), t.text3, s, min);
                }
                // A field's edge against the card it sits on (outlines: 3:1).
                for (n, s) in [("s1", t.surface1), ("s2", t.surface2)] {
                    need(&format!("hairline_strong/{n}"), t.hairline_strong, s, 3.0);
                }
                for (n, c, soft) in [("ok", t.ok, t.ok_soft), ("warn", t.warn, t.warn_soft), ("bad", t.bad, t.bad_soft), ("info", t.info, t.info_soft), ("violet", t.violet, t.violet_soft), ("accent_text", t.accent_text, t.accent_soft)] {
                    for (sn, s) in [("bg", t.bg), ("s1", t.surface1), ("s2", t.surface2)] {
                        need(&format!("{n}/{sn}"), c, s, 4.5);
                    }
                    need(&format!("{n}/soft"), c, over(soft, t.surface1), 4.5);
                }
                for (n, f) in [("accent", t.accent), ("hover", t.accent_hover), ("press", t.accent_press)] {
                    need(&format!("on_accent/{n}"), t.on_accent, f, 4.5);
                }
                need("on_ok", t.on_ok, t.ok, 4.5);
                need("on_bad", t.on_bad, t.bad, 4.5);
                need("on_violet", t.on_violet, t.violet, 4.5);
            }
        }
        assert!(fails.is_empty(), "{}", fails.join("\n"));
    }

    #[test]
    fn crossfade_ends_where_it_should() {
        let a = build(ThemeId::Dark, Accent::Ember);
        let b = build(ThemeId::Light, Accent::Ocean);
        assert_eq!(a.lerp(&b, 0.0), a);
        assert_eq!(b.lerp(&a, 0.0), b);
        assert_eq!(a.lerp(&b, 1.0), b);
        let mid = a.lerp(&b, 0.5);
        assert!(mid.bg != a.bg && mid.bg != b.bg);
        const { assert!(Tokens::FIELDS >= 50, "every token is in the fade") };
        for th in ThemeId::ALL {
            assert_eq!(ThemeId::parse(th.key()), Some(th));
            assert_eq!(Choice::parse(Choice::Fixed(th).key()), Some(Choice::Fixed(th)));
        }
        for ac in Accent::ALL {
            assert_eq!(Accent::parse(ac.key()), Some(ac));
        }
        assert_eq!(Choice::parse("system"), Some(Choice::System));
    }

    /// Colors come from the tokens: no hard-coded colors in the UI outside the palette tables, the brand mark and
    /// tests.
    #[test]
    fn no_hard_coded_colors() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
        // Also egui's stock spinner: it repaints every frame whatever Motion says (use `spinner`).
        let banned = ["Color32::from_rgb(", "from_rgba_", "from_white_alpha(", "from_black_alpha(", "from_gray(", "ui.spinner()", "egui::Spinner"];
        // Any named color but TRANSPARENT (Color32::GRAY, LIGHT_GRAY, WHITE ...): they ignore the theme.
        let named = |line: &str| {
            line.match_indices("Color32::").any(|(i, _)| {
                let rest = &line[i + 9..];
                let name: String = rest.chars().take_while(|c| c.is_ascii_uppercase() || *c == '_' || c.is_ascii_digit()).collect();
                name.len() > 1 && name != "TRANSPARENT" && name != "PLACEHOLDER"
            })
        };
        let mut bad = vec![];
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                // shot.rs is test-only: it draws its own test pictures.
                if p.extension().is_none_or(|x| x != "rs") || p.ends_with("theme.rs") || p.ends_with("shot.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let body = text.split("#[cfg(test)]").next().unwrap_or("");
                for (i, line) in body.lines().enumerate() {
                    if line.trim_start().starts_with("//") {
                        continue;
                    }
                    if banned.iter().any(|b| line.contains(b)) || named(line) {
                        bad.push(format!("{}:{}: {}", p.display(), i + 1, line.trim()));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "use tok() colors:\n{}", bad.join("\n"));
    }

    #[test]
    fn os_theme_answers_parse() {
        let reg = "\r\nHKEY_CURRENT_USER\\Software\\...\\Personalize\r\n    AppsUseLightTheme    REG_DWORD    0x1\r\n";
        assert_eq!(parse_reg_light(reg), Some(true));
        assert_eq!(parse_reg_light(&reg.replace("0x1", "0x0")), Some(false));
        assert_eq!(parse_reg_light("ERROR: not found"), None);
        assert_eq!(parse_gsettings_light("'prefer-dark'\n"), Some(false));
        assert_eq!(parse_gsettings_light("'default'\n"), Some(true));
        assert_eq!(parse_gsettings_light("junk"), None);
        // macOS: "Dark" when dark, nothing at all when light.
        assert!(!parse_apple_light("Dark\n"));
        assert!(parse_apple_light(""));
        assert!(parse_apple_light("\n"));
    }

    #[test]
    fn fonts_are_embedded() {
        for f in [INTER_REGULAR, INTER_MEDIUM, INTER_SEMIBOLD] {
            assert!(f.len() > 20_000 && f[..4] == [0, 1, 0, 0], "a TrueType font");
        }
        assert_eq!(rt("running now", Type::Micro, Color32::PLACEHOLDER).text(), "RUNNING NOW");
    }

    /// A row's actions only exist while it's hovered, so hovering one of them must keep the row hovered: otherwise
    /// the action fades out, the row is hovered again, the action comes back, forever.
    #[test]
    fn a_row_stays_hovered_while_the_pointer_is_on_its_button() {
        let ctx = egui::Context::default();
        let mut hover = 0.0;
        for _ in 0..60 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events: vec![egui::Event::PointerMoved(pos2(100.0, 20.0))],
                predicted_dt: 1.0 / 30.0,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let row = list_row(ui, Id::unique("row"), 52.0, false, None);
                hover = row.hover;
                ui.interact(row.rect.shrink(4.0), Id::unique("button"), Sense::click());
            });
            out.textures_delta.clear();
        }
        assert!(hover > 0.9, "the button took the row's hover away: {hover}");
    }
    /// Runs `f` in a row of `width` px (a 900 px window's content column) twice, and returns the widest it grew.
    fn widest(width: f32, mut f: impl FnMut(&mut egui::Ui)) -> f32 {
        let ctx = egui::Context::default();
        let mut used = 0.0;
        for _ in 0..2 {
            let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0))), ..Default::default() };
            let mut out = ctx.run_ui(raw, |ui| {
                ui.allocate_ui(vec2(width, 600.0), |ui| {
                    ui.set_max_width(width);
                    ui.horizontal(|ui| f(ui));
                    used = ui.min_rect().width();
                });
            });
            out.textures_delta.clear();
        }
        used
    }

    /// A 200-character name or error never widens a button, badge, label or nav row past the
    /// room it has (it is cut with an ellipsis, the whole text on hover).
    #[test]
    fn long_text_stays_inside_its_box_at_900_px() {
        let long = "a-very-long-project-or-environment-name-".repeat(5);
        assert!(long.chars().count() >= 200);
        let w = 640.0;
        let cases: Vec<(&str, f32)> = vec![
            ("button", widest(w, |ui| drop(button(ui, &long, Kind::Primary, Size::Md)))),
            ("button with icon", widest(w, |ui| drop(button_icon(ui, icon_play, &long, Kind::Secondary, Size::Lg)))),
            ("badge", widest(w, |ui| drop(badge(ui, &long, Tone::Warn)))),
            ("truncated label", widest(w, |ui| drop(ui.add(egui::Label::new(rt(&long, Type::Body, tok().text1)).truncate())))),
            (
                "painted put",
                widest(w, |ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
                    let used = crate::ui::text::put(ui.painter(), r.left_center(), Align2::LEFT_CENTER, &long, regular(13.0), tok().text1, 300.0);
                    assert!(used.width() <= 301.0, "put drew {} px", used.width());
                }),
            ),
            ("nav item", widest(w, |ui| drop(nav_item(ui, &long, false, Some(("12", Tone::Ok)))))),
        ];
        for (what, used) in cases {
            assert!(used <= w + 1.0, "{what} grew to {used} px in a {w} px column");
        }
    }
}
