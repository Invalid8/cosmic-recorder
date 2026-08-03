//! Design tokens and widget styles from design/design.pen.
//!
//! The design is drawn on a 1280-wide desktop; every style that has a corner
//! radius takes the app's UI scale so the chrome keeps the design's
//! proportions on real screens.

use iced::font::{Family, Stretch, Style as FontStyle, Weight};
use iced::widget::{button, container, overlay, pick_list};
use iced::{Background, Border, Color, Font, Shadow, Theme};

pub const FONT_GEIST: &[u8] = include_bytes!("../assets/Geist-800.ttf");
pub const FONT_INTER: &[u8] = include_bytes!("../assets/Inter-400.ttf");
pub const FONT_INTER_BOLD: &[u8] = include_bytes!("../assets/Inter-700.ttf");
pub const FONT_PLEX_MONO: &[u8] = include_bytes!("../assets/PlexMono-700.ttf");

const fn font(family: &'static str, weight: Weight) -> Font {
    Font {
        family: Family::Name(family),
        weight,
        stretch: Stretch::Normal,
        style: FontStyle::Normal,
    }
}

/// Brand/headings: Geist ExtraBold (the design's $font-heading at 800).
pub const BRAND: Font = font("Geist ExtraBold", Weight::Normal);
/// Body copy: Inter ($font-body).
pub const BODY: Font = font("Inter", Weight::Normal);
pub const BODY_BOLD: Font = font("Inter", Weight::Bold);
/// Values, timers, section labels: IBM Plex Mono Bold ($font-mono at 800).
pub const MONO: Font = font("IBM Plex Mono", Weight::Bold);

/// The classic Cosmo red, used when the user opts out of the system accent.
pub const DEFAULT_ACCENT: Color = Color::from_rgb(1.0, 0.231, 0.188); // #FF3B30

/// Live accent, packed 0x00RRGGBB. Defaults to Cosmo red; set from the
/// user's COSMIC theme at startup (and when the setting changes).
static ACCENT_PACKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x00FF_3B30);

pub fn set_accent(color: Color) {
    let packed = ((color.r.clamp(0.0, 1.0) * 255.0) as u32) << 16
        | ((color.g.clamp(0.0, 1.0) * 255.0) as u32) << 8
        | (color.b.clamp(0.0, 1.0) * 255.0) as u32;
    ACCENT_PACKED.store(packed, std::sync::atomic::Ordering::Relaxed);
}

pub fn accent_color() -> Color {
    let packed = ACCENT_PACKED.load(std::sync::atomic::Ordering::Relaxed);
    Color::from_rgb8((packed >> 16) as u8, (packed >> 8) as u8, packed as u8)
}

/// The accent of the user's COSMIC theme (Dark or Light per the current
/// mode), read straight from cosmic-config. The theme config is versioned
/// (v1, v2, …) and COSMIC only keeps the HIGHEST version current — older
/// version dirs linger with stale colors, so always read the newest one.
pub fn detect_system_accent() -> Option<Color> {
    let cosmic = dirs::config_dir()?.join("cosmic");
    let dark = std::fs::read_to_string(cosmic.join("com.system76.CosmicTheme.Mode/v1/is_dark"))
        .map(|raw| raw.trim() == "true")
        .unwrap_or(true);
    let theme_dir = cosmic.join(format!(
        "com.system76.CosmicTheme.{}",
        if dark { "Dark" } else { "Light" }
    ));

    let mut versions: Vec<u32> = std::fs::read_dir(&theme_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.strip_prefix('v')?.parse().ok())
        .collect();
    versions.sort_unstable_by(|a, b| b.cmp(a));

    for version in versions {
        let Ok(raw) = std::fs::read_to_string(theme_dir.join(format!("v{version}/accent"))) else {
            continue;
        };
        if let Some(color) = parse_accent(&raw) {
            return Some(color);
        }
    }
    None
}

/// Both accent encodings COSMIC has used: hex strings (`base: "#63D0DFFF"`,
/// v2) and RGB float structs (`base: (red: 0.9, …)`, v1).
fn parse_accent(raw: &str) -> Option<Color> {
    let base = raw.split("base:").nth(1)?;
    if let Some(hex) = base.split('"').nth(1) {
        let hex = hex.trim_start_matches('#');
        if hex.len() >= 6 {
            return Some(Color::from_rgb8(
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ));
        }
        return None;
    }
    let channel = |name: &str| -> Option<f32> {
        base.split(name)
            .nth(1)?
            .split(',')
            .next()?
            .trim()
            .trim_start_matches(':')
            .trim()
            .parse()
            .ok()
    };
    Some(Color::from_rgb(
        channel("red")?,
        channel("green")?,
        channel("blue")?,
    ))
}

pub const TEXT: Color = Color::WHITE;
pub const TEXT_MUTED: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.63);
pub const TEXT_FAINT: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.5);

const fn white(alpha: f32) -> Color {
    Color::from_rgba(1.0, 1.0, 1.0, alpha)
}

fn accent(alpha: f32) -> Color {
    Color {
        a: alpha,
        ..accent_color()
    }
}

fn rounded(fill: Color, line: Color, radius: f32) -> container::Style {
    container::Style {
        background: Some(Background::Color(fill)),
        border: Border {
            color: line,
            width: 1.0,
            radius: radius.into(),
        },
        text_color: Some(TEXT),
        // Soft and tight: a wide blur gets clipped at the surface edges and
        // reads as dirty bands beside the dock.
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.32),
            offset: iced::Vector::new(0.0, 5.0),
            blur_radius: 13.0,
        },
        ..Default::default()
    }
}

/// The main dock bar: #080809D8 on #FFFFFF30, radius 14.
pub fn dock(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        rounded(
            Color::from_rgba8(0x08, 0x08, 0x09, 0.85),
            white(0.19),
            14.0 * s,
        )
    }
}

/// Floating pills (compact recorder): #080809D8 on #FFFFFF30, radius 14.
pub fn pill(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        rounded(
            Color::from_rgba8(0x08, 0x08, 0x09, 0.92),
            white(0.19),
            14.0 * s,
        )
    }
}

/// The screen picker popup: same glass, radius 12.
pub fn picker(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        rounded(
            Color::from_rgba8(0x08, 0x08, 0x09, 0.92),
            white(0.19),
            12.0 * s,
        )
    }
}

/// The settings panel: #080809E8 on #FFFFFF30, radius 16.
pub fn panel(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        rounded(
            Color::from_rgba8(0x08, 0x08, 0x09, 0.94),
            white(0.19),
            16.0 * s,
        )
    }
}

/// The countdown card: thinner glass than the working panels.
pub fn glass_card(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        rounded(
            Color::from_rgba8(0x0A, 0x0A, 0x0E, 0.72),
            white(0.22),
            18.0 * s,
        )
    }
}

/// Recording badge / timer chip: red-tinted glass.
pub fn timer_chip(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| rounded(accent(0.13), accent(0.65), 10.0 * s)
}

/// The move handle at the left edge of the dock and pill.
pub fn handle(s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(white(0.06))),
        border: Border {
            color: white(0.09),
            width: 1.0,
            radius: (8.0 * s).into(),
        },
        ..Default::default()
    }
}

/// A plain rounded fill with no border or shadow (dots, stop squares).
pub fn fill(color: Color, radius: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: radius.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A rounded outline with no fill (the idle record ring).
pub fn ring(color: Color, width: f32, radius: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        border: Border {
            color,
            width,
            radius: radius.into(),
        },
        ..Default::default()
    }
}

/// The dimmed screen area outside a kept region selection.
pub fn veil(_: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.35))),
        ..Default::default()
    }
}

/// The dragged-out / kept selection rectangle.
pub fn marquee(filled: bool, s: f32) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: filled.then_some(Background::Color(white(0.06))),
        border: Border {
            color: accent_color(),
            width: 2.0,
            radius: (4.0 * s).into(),
        },
        ..Default::default()
    }
}

fn chip_base(fill: Color, line: Color, radius: f32) -> button::Style {
    button::Style {
        background: Some(Background::Color(fill)),
        text_color: TEXT,
        border: Border {
            color: line,
            width: 1.0,
            radius: radius.into(),
        },
        ..Default::default()
    }
}

/// Glass control chip (#FFFFFF14 on #FFFFFF22, radius 9); red-tinted when
/// `active`.
pub fn chip(s: f32, active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
        if active {
            let mut style = chip_base(
                accent(if hover { 0.25 } else { 0.14 }),
                accent(0.33),
                9.0 * s,
            );
            style.text_color = accent_color();
            style
        } else {
            chip_base(white(if hover { 0.16 } else { 0.08 }), white(0.13), 9.0 * s)
        }
    }
}

/// The settings value select (a pick_list).
pub fn select(s: f32, active: bool) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
    move |_, status| {
        let hover = matches!(
            status,
            pick_list::Status::Hovered | pick_list::Status::Opened { .. }
        );
        let (fill, line, text) = if active {
            (
                accent(if hover { 0.25 } else { 0.14 }),
                accent(0.33),
                accent_color(),
            )
        } else {
            (white(if hover { 0.16 } else { 0.08 }), white(0.13), TEXT)
        };
        pick_list::Style {
            text_color: text,
            placeholder_color: TEXT_MUTED,
            handle_color: text,
            background: Background::Color(fill),
            border: Border {
                color: line,
                width: 1.0,
                radius: (9.0 * s).into(),
            },
        }
    }
}

/// The dropdown menu a select opens.
pub fn select_menu(s: f32) -> impl Fn(&Theme) -> overlay::menu::Style {
    move |_| overlay::menu::Style {
        background: Background::Color(Color::from_rgba8(0x11, 0x11, 0x15, 0.98)),
        border: Border {
            color: white(0.16),
            width: 1.0,
            radius: (10.0 * s).into(),
        },
        text_color: TEXT,
        selected_text_color: accent_color(),
        selected_background: Background::Color(accent(0.16)),
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.6),
            offset: iced::Vector::new(0.0, 8.0),
            blur_radius: 24.0,
        },
    }
}

/// The big record / stop / pause action button.
pub fn record_button(radius: f32) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let base = accent_color();
        let lighter = Color::from_rgb(
            base.r + (1.0 - base.r) * 0.18,
            base.g + (1.0 - base.g) * 0.18,
            base.b + (1.0 - base.b) * 0.18,
        );
        button::Style {
            background: Some(Background::Color(if hover { lighter } else { base })),
            text_color: TEXT,
            border: Border {
                radius: radius.into(),
                ..Default::default()
            },
            shadow: Shadow {
                color: accent(0.4),
                offset: iced::Vector::new(0.0, 0.0),
                blur_radius: 18.0,
            },
            ..Default::default()
        }
    }
}

/// Invisible button wrapper (clickable areas without chrome).
pub fn ghost(_: &Theme, status: button::Status) -> button::Style {
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(white(if hover { 0.05 } else { 0.0 }))),
        text_color: TEXT,
        border: Border {
            radius: 10.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}
