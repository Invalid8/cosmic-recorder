//! The Cosmic dock: a wlr-layer-shell surface morphed between the dock,
//! compact pill, countdown card and region overlay, plus a second surface
//! for whichever panel is open above it.
//!
//! The panel is deliberately *not* the same surface as the bar. Growing one
//! surface to make room for a panel means the compositor briefly presents the
//! old buffer at the new geometry, which is what made the bar flash when a
//! panel closed. A separate surface leaves the bar continuously mapped.
//!
//! Dimensions are design pixels from design/design.pen (a 1280-wide desktop),
//! multiplied by `App::scale`. Screen size comes from [`outputs`] before any
//! surface exists.
//!
//! Dragging opens a third, fullscreen surface that draws the bar at the
//! cursor — pure re-rendering, no compositor round-trips. The bar surface
//! hides underneath without resizing, and on drop moves to where the drag
//! surface already shows it before that surface goes away.
//!
//! The portal is negotiated *before* the countdown: `Screencast::start` is
//! what shows the permission dialog, and doing it later put that dialog in
//! the video.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use iced::widget::{Space, button, column, container, mouse_area, pick_list, row, stack, text};
use iced::window;
use iced::{
    Alignment, Color, Element, Event, Length, Point, Subscription, Task, Vector, event, keyboard,
    mouse,
};
use iced_layershell::build_pattern::daemon;
use iced_layershell::reexport::{
    Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption,
};
use iced_layershell::settings::{LayerShellSettings, Settings, StartMode};
use iced_layershell::to_layer_message;
use tokio::sync::{mpsc, oneshot};

use crate::config::AppConfig;
use crate::icons::{self, icon};
use crate::outputs;
use crate::recorder::{
    self, AudioDevice, Control, FrameRate, PortalStream, Quality, RecordingProfile, Region,
    SoundMix,
};
use crate::theme;

const DESIGN_SCREEN_WIDTH: f32 = 1280.0;
/// Above COSMIC's own dock at the bottom of the screen (design: 66px).
const INITIAL_BOTTOM: f32 = 66.0;
const MIN_DRAG: f32 = 8.0;
const COUNTDOWN_SECONDS: u8 = 3;
/// Cursor travel below this is a click (enters click-move-click placement),
/// above it a hold-drag that drops on release.
const DRAG_PLACE_THRESHOLD: f32 = 6.0;
const PANEL_ANIM: Duration = Duration::from_millis(220);
/// Between the bar and the panel above it (design px).
const PANEL_GAP: f32 = 10.0;
/// The dock bar and the settings panel share one width so their edges line up.
const DOCK_WIDTH: f32 = 560.0;

pub fn run(initial_state: Option<String>, record_now: bool) -> Result<()> {
    let target = match initial_state.as_deref() {
        None | Some("dock") => Mode::Dock,
        Some("settings") => Mode::Settings,
        Some("compact") => Mode::Compact,
        Some("region") => Mode::RegionSelect,
        Some(other) => anyhow::bail!("unknown --ui-state {other:?}"),
    };
    let screen = outputs::logical_size();
    apply_accent(&AppConfig::load());
    let shortcut_registered = crate::shortcut::ensure();
    daemon(
        move || {
            let mut app = App::new(target, screen, shortcut_registered, record_now);
            let bar = Task::done(Message::NewLayerShell {
                settings: app.bar_settings(),
                id: app.bar,
            });
            // Booting straight into a panel state (`--ui-state settings`)
            // needs its surface too; every later change goes through the
            // same reconciliation.
            let wanted = wanted_panel(&app);
            let panel = set_panel(&mut app, wanted);
            (app, Task::batch([bar, panel]))
        },
        namespace,
        update,
        view,
    )
    .style(style)
    .subscription(subscription)
    // Background: the runtime opens no surface of its own, so every surface
    // this app has is one it asked for and can close independently. The
    // settings below are therefore only defaults — each surface carries its
    // own `NewLayerShellSettings`.
    .settings(Settings {
        layer_settings: LayerShellSettings {
            start_mode: StartMode::Background,
            ..Default::default()
        },
        ..Default::default()
    })
    .font(icons::FONT_BYTES)
    .font(theme::FONT_GEIST)
    .font(theme::FONT_INTER)
    .font(theme::FONT_INTER_BOLD)
    .font(theme::FONT_PLEX_MONO)
    .run()
    .map_err(|e| anyhow::anyhow!("layer shell error: {e:?}"))
}

fn namespace() -> String {
    String::from("cosmic-recorder")
}

/// The accent follows the user's COSMIC theme unless they opted for the
/// classic red in settings.
pub fn apply_accent(config: &AppConfig) {
    if config.classic_accent {
        theme::set_accent(theme::DEFAULT_ACCENT);
    } else if let Some(color) = theme::detect_system_accent() {
        theme::set_accent(color);
    } else {
        theme::set_accent(theme::DEFAULT_ACCENT);
    }
}

/// Surface size for the bottom-anchored floating modes.
///
/// Settings is the same size as the dock: the panel it opens lives on its
/// own surface, so the bar underneath it never changes size.
fn floating_surface(mode: Mode, scale: f32, hidden: bool) -> (u32, u32) {
    let su = |v: f32| (v * scale).round().max(1.0) as u32;
    match mode {
        Mode::Dock | Mode::Settings => (su(620.0), su(78.0)),
        // Recording with the UI hidden: a 1×1 dot of nothing.
        Mode::Compact if hidden => (1, 1),
        Mode::Compact => (su(400.0), su(70.0)),
        Mode::Countdown => (su(470.0), su(200.0)),
        Mode::RegionSelect | Mode::RegionReady => (0, 0),
    }
}

fn margins_for(screen: (u32, u32), pos: (f32, f32), size: (u32, u32)) -> (i32, i32, i32, i32) {
    let (sw, sh) = (screen.0 as f32, screen.1 as f32);
    let (w, h) = (size.0 as f32, size.1 as f32);
    let left = (pos.0 - w / 2.0).clamp(0.0, (sw - w).max(0.0));
    let bottom = pos.1.clamp(0.0, (sh - h).max(0.0));
    (0, 0, bottom.round() as i32, left.round() as i32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    FullScreen,
    Region,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Dock,
    Settings,
    Compact,
    RegionSelect,
    /// A region was dragged out and stays highlighted until the user records,
    /// redraws, or dismisses it.
    RegionReady,
    /// The centered 3-2-1 card before a recording starts.
    Countdown,
}

/// A granted stream parked while the countdown runs. `PortalStream` is neither
/// `Clone` nor `Debug` but iced messages must be both — hence the `Arc`.
#[derive(Clone)]
struct PendingStream(Arc<Mutex<Option<PortalStream>>>);

impl PendingStream {
    fn new(stream: PortalStream) -> Self {
        Self(Arc::new(Mutex::new(Some(stream))))
    }

    fn take(&self) -> Option<PortalStream> {
        self.0.lock().ok()?.take()
    }
}

impl std::fmt::Debug for PendingStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingStream")
    }
}

/// The index is part of the identity: matching on the displayed string alone
/// silently selected the first of two identically-labelled devices.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuOption {
    index: usize,
    label: String,
}

impl std::fmt::Display for MenuOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

/// The select's width follows its widest option.
const LABEL_LIMIT: usize = 20;

/// Device names for the select, shortened so they stay *distinguishable*.
///
/// Hardware descriptions share long prefixes — both mics on this machine are
/// "Cannon Point-LP High Definition Audio Controller …", differing only in the
/// last two words. Truncating those to fit renders them identically, which
/// makes the earpiece mic unpickable. So drop the leading words every name
/// shares before truncating, keeping at least one word of each.
fn device_labels(devices: &[AudioDevice]) -> Vec<String> {
    let mut labels: Vec<Vec<&str>> = devices
        .iter()
        .map(|device| device.label.split_whitespace().collect())
        .collect();

    while labels.len() > 1
        && labels.iter().all(|words| words.len() > 1)
        && labels
            .windows(2)
            .all(|pair| pair[0].first() == pair[1].first())
    {
        for words in &mut labels {
            words.remove(0);
        }
    }

    labels
        .into_iter()
        .map(|words| elide(&words.join(" ")))
        .collect()
}

/// Shorten by cutting the *middle*, not the tail.
///
/// Device names often differ only in their last word — "HDMI / DisplayPort 1
/// Output" versus "… 2 Output" — so trimming the end is precisely the wrong
/// place to cut. Keeping both ends keeps them apart.
fn elide(label: &str) -> String {
    let chars: Vec<char> = label.chars().collect();
    if chars.len() <= LABEL_LIMIT {
        return label.to_owned();
    }
    let keep = LABEL_LIMIT - 1;
    let head = keep / 2;
    let tail = keep - head;
    chars[..head]
        .iter()
        .chain(std::iter::once(&'…'))
        .chain(&chars[chars.len() - tail..])
        .collect()
}

/// What is open on the panel surface above the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panel {
    Settings,
    Picker,
}

impl Panel {
    /// The panel's own content height, which the reveal animation grows to.
    fn content_height(self) -> f32 {
        match self {
            Panel::Settings => 279.0,
            Panel::Picker => 60.0,
        }
    }

    /// The surface is taller than the content on purpose. A `pick_list` menu
    /// is drawn in an overlay layer *inside* its own surface and cannot be
    /// shown outside it, so the spare room beyond the panel is the headroom a
    /// dropdown opens into. See docs/known-issues.md #4.
    fn surface_height(self) -> f32 {
        match self {
            Panel::Settings => 279.0 + 174.0,
            // The picker has no dropdowns to make room for.
            Panel::Picker => 62.0,
        }
    }
}

/// One settings select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Menu {
    Mic,
    System,
    Mix,
    Profile,
    FrameRate,
    Quality,
    SaveDir,
    ShowUi,
    Accent,
}

struct Recording {
    stop: Option<oneshot::Sender<()>>,
    control: mpsc::UnboundedSender<Control>,
    output: Option<PathBuf>,
    /// Set once the pipeline reports frames flowing; the timer is measured
    /// from here so it matches the video's duration, not the UI's tick count.
    started_at: Option<Instant>,
    paused_at: Option<Instant>,
    paused_total: Duration,
    /// Frozen the moment stop is pressed so finalization doesn't keep the
    /// timer counting past the end of the actual video.
    final_seconds: Option<u64>,
    /// When the stop was requested. Repeat stops inside the grace window are
    /// ignored — an impatient double-click must never force-abort (and
    /// destroy) a recording that is finalizing normally.
    stop_requested_at: Option<Instant>,
    /// Revealing the UI the moment an abort is *requested*, rather than when
    /// the pipeline confirms, is what put the dock into finished videos.
    aborting: bool,
    generation: u64,
    /// Feeds (seconds, paused) to the panel indicator.
    tray_tx: tokio::sync::watch::Sender<(u64, bool)>,
}

impl Recording {
    fn paused(&self) -> bool {
        self.paused_at.is_some()
    }

    fn seconds(&self) -> u64 {
        if let Some(frozen) = self.final_seconds {
            return frozen;
        }
        let Some(started) = self.started_at else {
            return 0;
        };
        let mut paused = self.paused_total;
        if let Some(since) = self.paused_at {
            paused += since.elapsed();
        }
        started.elapsed().saturating_sub(paused).as_secs()
    }
}

struct App {
    config: AppConfig,
    /// The layer surface the dock/pill/card is drawn on. Every geometry
    /// action names a surface now, and this is the one that morphs.
    bar: window::Id,
    /// The panel surface, while one is open. Created and destroyed rather
    /// than resized into and out of the bar.
    panel: Option<(window::Id, Panel)>,
    mode: Mode,
    target: Target,
    region: Option<(Region, Option<(u32, u32)>)>,
    mic_muted: bool,
    recording: Option<Recording>,
    /// A portal grant obtained before the countdown, waiting for it to finish.
    pending_stream: Option<PendingStream>,
    /// Quit was requested while a recording was running; exit once it saves.
    quitting: bool,
    /// Bumped per recording so results from an abandoned (force-stopped)
    /// session can't clobber a newer one.
    generation: u64,
    status: String,
    mics: Vec<AudioDevice>,
    outputs: Vec<AudioDevice>,
    screen: (u32, u32),
    scale: f32,
    /// Where the user dragged the dock: (center x, margin above screen bottom
    /// of the base bar).
    pos: (f32, f32),
    /// A drag (hold or click-move-click) is in progress.
    dragging: bool,
    /// The fullscreen surface that draws the bar while it is dragged. It
    /// outlives the drop briefly, so the bar is never missing from screen.
    drag_surface: Option<window::Id>,
    /// Top-left of the bar surface, which stays put during a drag. A held
    /// button keeps the pointer on it, so its events are offset by this.
    drag_bar_origin: Vector,
    /// Cursor offset within the bar box, fixed at the first dragged move.
    drag_grab: Option<Vector>,
    /// The drag surface is on screen, so the bar surface can hide.
    drag_live: bool,
    /// Dropped: the bar surface is moving under the drag surface and stays
    /// hidden until it has, or it would show a frame at its old place.
    drag_landing: bool,
    /// The bar traveled during this drag (hold-drag drops on release).
    drag_moved: bool,
    /// A clean click armed click-move-click placement: next click drops.
    drag_armed: bool,
    /// Where the bar was when the drag began, for Esc to cancel back to.
    drag_origin: (f32, f32),
    /// The panel reveal animation restarts when the surface resize lands.
    panel_anim_pending: bool,
    /// Mid two-phase morph: a transparent frame is on screen so the
    /// compositor's stale-buffer flash during the resize shows nothing.
    morph_blank: bool,
    show_picker: bool,
    countdown: u8,
    /// When the countdown number last changed, for the pop animation.
    countdown_tick_at: Instant,
    /// When the settings/picker panel was opened, for the reveal animation.
    panel_anim: Option<Instant>,
    /// Panel status-area indicator; dropping it removes the icon.
    tray: Option<zbus::Connection>,
    /// A tray registration is in flight (guards double-starts).
    tray_starting: bool,
    /// The click-through region border drawn while a region recording runs.
    overlay_child: Option<std::process::Child>,
    /// How to stop a hidden recording, shown on the countdown card.
    stop_hint: String,
    /// Launched with `--record`: start the countdown right after boot.
    autostart_record: bool,
    overlay_size: Option<(u32, u32)>,
    cursor: Point,
    grab: Option<Point>,
}

impl App {
    fn new(mode: Mode, screen: (u32, u32), shortcut_registered: bool, record_now: bool) -> Self {
        // Dev states (--ui-state) come with staged data so they render like
        // the design mockups instead of empty shells. Behind a feature flag:
        // a fabricated recording must never be reachable in a release build.
        #[cfg(feature = "dev-ui")]
        let recording = (mode == Mode::Compact).then(|| {
            let (stop, _) = oneshot::channel();
            let (control, _rx) = mpsc::unbounded_channel();
            let (tray_tx, _) = tokio::sync::watch::channel((18u64, false));
            Recording {
                stop: Some(stop),
                control,
                output: Some(PathBuf::from("/tmp/preview.mp4")),
                started_at: Some(Instant::now() - Duration::from_secs(18)),
                paused_at: None,
                paused_total: Duration::ZERO,
                final_seconds: None,
                stop_requested_at: None,
                aborting: false,
                generation: 0,
                tray_tx,
            }
        });
        #[cfg(not(feature = "dev-ui"))]
        let recording = None;

        let scale = (screen.0 as f32 / DESIGN_SCREEN_WIDTH).clamp(1.0, 2.5);
        let config = AppConfig::load();
        let pos = config
            .dock_pos
            .filter(|(x, y)| {
                *x >= 0.0 && *x <= screen.0 as f32 && *y >= 0.0 && *y <= screen.1 as f32
            })
            .unwrap_or((screen.0 as f32 / 2.0, INITIAL_BOTTOM * scale));
        let stop_hint = if shortcut_registered {
            String::from("Stop anytime: Super+Shift+S · or open Cosmic Recorder again")
        } else {
            String::from("Stop anytime: open Cosmic Recorder again, or run cosmic-recorder --stop")
        };
        Self {
            config,
            bar: window::Id::unique(),
            panel: None,
            mode,
            target: Target::FullScreen,
            region: None,
            mic_muted: false,
            recording,
            pending_stream: None,
            quitting: false,
            generation: 0,
            status: String::from("Ready to record"),
            mics: recorder::list_devices(false),
            outputs: recorder::list_devices(true),
            screen,
            scale,
            pos,
            dragging: false,
            drag_surface: None,
            drag_landing: false,
            drag_bar_origin: Vector::new(0.0, 0.0),
            drag_grab: None,
            drag_live: false,
            drag_moved: false,
            drag_armed: false,
            drag_origin: (0.0, 0.0),
            panel_anim_pending: false,
            morph_blank: false,
            show_picker: false,
            countdown: 0,
            countdown_tick_at: Instant::now(),
            panel_anim: None,
            tray: None,
            tray_starting: false,
            overlay_child: None,
            stop_hint,
            autostart_record: record_now && mode == Mode::Dock,
            overlay_size: None,
            cursor: Point::ORIGIN,
            grab: None,
        }
    }

    fn s(&self, v: f32) -> f32 {
        v * self.scale
    }

    fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    /// Recording with the recorder kept out of the video: no UI at all.
    fn recorder_hidden(&self) -> bool {
        !self.config.show_recorder && self.recording.is_some()
    }

    /// Panels open below the dock once it has been dragged to the top half,
    /// unless only the other side has room for the settings panel.
    fn panels_below(&self) -> bool {
        let sh = self.screen.1 as f32;
        let preferred = self.pos.1 > sh / 2.0;
        let room = |below: bool| {
            if below {
                self.pos.1
            } else {
                sh - self.pos.1 - self.base_height()
            }
        };
        let needed = self.s(Panel::Settings.content_height() + PANEL_GAP);
        if room(preferred) >= needed || room(preferred) >= room(!preferred) {
            preferred
        } else {
            !preferred
        }
    }

    /// Height of the bar itself (dock or pill) — the thing `pos` anchors.
    fn base_height(&self) -> f32 {
        let base = match self.mode {
            Mode::Compact => Mode::Compact,
            _ => Mode::Dock,
        };
        floating_surface(base, self.scale, false).1 as f32
    }

    /// The edge of its surface the bar hugs: the one away from the panel.
    fn bar_edge(&self) -> iced::alignment::Vertical {
        if self.panels_below() {
            iced::alignment::Vertical::Top
        } else {
            iced::alignment::Vertical::Bottom
        }
    }

    /// Where the bar is on screen: (left, top, width, height).
    fn bar_box(&self) -> (f32, f32, f32, f32) {
        let base = floating_surface(self.mode, self.scale, false);
        let (w, h) = (base.0 as f32, base.1 as f32);
        let (sw, sh) = (self.screen.0 as f32, self.screen.1 as f32);
        let left = (self.pos.0 - w / 2.0).clamp(0.0, (sw - w).max(0.0));
        let top = (sh - self.pos.1 - h).clamp(0.0, (sh - h).max(0.0));
        (left, top, w, h)
    }

    fn surface_size(&self) -> (u32, u32) {
        match self.mode {
            Mode::RegionSelect | Mode::RegionReady => self.screen,
            Mode::Compact => floating_surface(Mode::Compact, self.scale, self.recorder_hidden()),
            mode => floating_surface(mode, self.scale, false),
        }
    }

    /// Re-anchor the surface for the current mode at the dragged position.
    /// The bar edge stays put: panels grow away from it (up normally, down
    /// when the dock lives in the top half of the screen).
    fn morph(&self) -> Task<Message> {
        let size = self.surface_size();
        let (sw, sh) = (self.screen.0 as f32, self.screen.1 as f32);
        let (w, h) = (size.0 as f32, size.1 as f32);
        let left = (self.pos.0 - w / 2.0).clamp(0.0, (sw - w).max(0.0));
        let (anchor, margin) = if self.panels_below() {
            let top = (sh - self.pos.1 - self.base_height()).clamp(0.0, (sh - h).max(0.0));
            (
                Anchor::Top | Anchor::Left,
                (top.round() as i32, 0, 0, left.round() as i32),
            )
        } else {
            let bottom = self.pos.1.clamp(0.0, (sh - h).max(0.0));
            (
                Anchor::Bottom | Anchor::Left,
                (0, 0, bottom.round() as i32, left.round() as i32),
            )
        };
        self.reanchor(anchor, size, margin)
    }

    fn morph_fullscreen(&self) -> Task<Message> {
        self.reanchor(
            Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
            (0, 0),
            (0, 0, 0, 0),
        )
    }

    /// Center of the screen (no anchors): the countdown card.
    fn morph_center(&self) -> Task<Message> {
        self.reanchor(
            Anchor::empty(),
            floating_surface(Mode::Countdown, self.scale, false),
            (0, 0, 0, 0),
        )
    }

    /// Re-anchor, resize and re-margin the bar surface in one batch.
    fn reanchor(
        &self,
        anchor: Anchor,
        size: (u32, u32),
        margin: (i32, i32, i32, i32),
    ) -> Task<Message> {
        Task::batch([
            Task::done(Message::AnchorSizeChange {
                id: self.bar,
                anchor,
                size,
            }),
            Task::done(Message::MarginChange {
                id: self.bar,
                margin,
            }),
        ])
    }

    /// The panel surface, hugging the bar's outward edge across the same
    /// gap the stacked layout used, and the same width so the two line up.
    ///
    /// The height is trimmed to the room actually available rather than the
    /// margin being clamped: clamping would slide the panel back over the
    /// bar on a short screen, whereas a shorter surface just means less
    /// dropdown headroom.
    fn panel_settings(&self, panel: Panel) -> NewLayerShellSettings {
        let width = floating_surface(Mode::Dock, self.scale, false).0;
        let (sw, sh) = (self.screen.0 as f32, self.screen.1 as f32);
        let left = (self.pos.0 - width as f32 / 2.0).clamp(0.0, (sw - width as f32).max(0.0));
        let gap = self.s(PANEL_GAP);
        // Distance from the screen edge the panel is anchored to, to the
        // panel's own bar-facing edge.
        let offset = if self.panels_below() {
            sh - self.pos.1 + gap
        } else {
            self.pos.1 + self.base_height() + gap
        };
        let height = self
            .s(panel.surface_height())
            .min((sh - offset).max(0.0))
            .round()
            .max(1.0) as u32;
        let offset = offset.round().max(0.0) as i32;
        let left = left.round() as i32;
        let (anchor, margin) = if self.panels_below() {
            (Anchor::Top | Anchor::Left, (offset, 0, 0, left))
        } else {
            (Anchor::Bottom | Anchor::Left, (0, 0, offset, left))
        };
        NewLayerShellSettings {
            size: Some((width, height)),
            layer: Layer::Top,
            anchor,
            exclusive_zone: Some(-1),
            margin: Some(margin),
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            output_option: OutputOption::Active,
            events_transparent: false,
            namespace: None,
        }
    }

    /// The layer surface the bar lives on, described for `NewLayerShell`.
    ///
    /// `exclusive_zone: -1` is what lets the dock sit at true screen
    /// coordinates over COSMIC's own panel, rather than being pushed out of
    /// the area that panel reserves.
    fn bar_settings(&self) -> NewLayerShellSettings {
        let (anchor, size, margin) = if matches!(self.mode, Mode::RegionSelect | Mode::RegionReady)
        {
            (
                Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
                None,
                (0, 0, 0, 0),
            )
        } else {
            let size = self.surface_size();
            (
                Anchor::Bottom | Anchor::Left,
                Some(size),
                margins_for(self.screen, self.pos, size),
            )
        };
        NewLayerShellSettings {
            size,
            layer: Layer::Top,
            anchor,
            exclusive_zone: Some(-1),
            margin: Some(margin),
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            output_option: OutputOption::Active,
            events_transparent: false,
            namespace: None,
        }
    }

    fn recording_config(&self) -> recorder::Config {
        let mut config = recorder::Config {
            mix: self.config.mix,
            mic_device: self.config.mic_device.clone(),
            system_device: self.config.system_device.clone(),
            quality: self.config.quality,
            profile: self.config.profile,
            framerate: self.config.framerate,
            save_dir: self.config.save_dir.clone(),
            ..recorder::Config::default()
        };
        if self.target == Target::Region
            && let Some((region, reference)) = self.region
        {
            config.region = Some(region);
            config.region_reference = reference;
        }
        config
    }

    fn target_label(&self) -> String {
        match self.target {
            Target::FullScreen => String::from("Screen"),
            Target::Region => match self.region {
                Some((r, _)) => format!("{}×{}", r.width, r.height),
                None => String::from("Region"),
            },
        }
    }
}

#[to_layer_message(multi)]
#[derive(Debug, Clone)]
enum Message {
    RecordPressed,
    PauseToggle,
    MicToggle,
    SettingsToggle,
    PickerToggle,
    Quit,
    PickFullScreen,
    PickRegion,
    MenuPicked(Menu, usize),
    /// Re-enumerated capture devices (mics, outputs).
    DevicesRefreshed(Vec<AudioDevice>, Vec<AudioDevice>),
    TrayStarted(zbus::Connection),
    RegionConfirm,
    RegionRedo,
    RegionCancel,
    DragStart,
    DragLiveCheck,
    /// A click on the drag surface: places the bar if it is following the
    /// cursor after a click on the grip.
    DragPlace,
    /// The dropped bar has moved; it can show again.
    DragLanded(window::Id),
    /// The bar is showing in its new place; the drag surface can go.
    DragSurfaceDone(window::Id),
    /// Two-phase mode morph: blank frame is up, do the actual resize.
    MorphNow,
    MorphBlankClear,
    /// SIGHUP (`--record`, panel applet): start recording, or stop one.
    RecordToggleRequested,
    AutoRecord,
    CancelCountdown,
    CountdownTick,
    /// SIGUSR1 from `cosmic-recorder --stop`, a relaunch, or Super+Shift+S.
    StopRequested,
    /// The force-stopped pipeline never confirmed; reveal the dock anyway.
    ForceReveal,
    /// The portal has answered. `Ok` carries the granted stream, waiting for
    /// the countdown; `Err` is a refusal or a cancelled dialog.
    PortalReady(u64, Result<PendingStream, String>),
    /// A discarded grant has been handed back to the compositor.
    PortalClosed,
    Started(u64, PathBuf),
    Finished(u64, Result<recorder::Recorded, String>),
    /// Quit, now that any recording has finished saving.
    QuitNow,
    Tick,
    IcedEvent(window::Id, Event),
    Noop,
}

fn subscription(app: &App) -> Subscription<Message> {
    let mut subs = vec![
        // Every surface's events arrive on one stream, so each carries the
        // id of the surface it happened on.
        event::listen_with(|event, status, id| match status {
            event::Status::Ignored => Some(Message::IcedEvent(id, event)),
            event::Status::Captured => None,
        }),
        Subscription::run(stop_signals),
        Subscription::run(pause_signals),
        Subscription::run(record_signals),
        Subscription::run(term_signals),
        Subscription::run(interrupt_signals),
    ];
    if app.autostart_record {
        subs.push(iced::time::every(Duration::from_millis(200)).map(|_| Message::AutoRecord));
    }
    if app
        .recording
        .as_ref()
        .is_some_and(|r| r.started_at.is_some() && !r.paused() && r.final_seconds.is_none())
    {
        subs.push(iced::time::every(Duration::from_millis(500)).map(|_| Message::Tick));
    }
    if app.mode == Mode::Countdown {
        subs.push(iced::time::every(Duration::from_secs(1)).map(|_| Message::CountdownTick));
    }
    // Animation frames: the countdown pop and the panel reveal.
    if app.mode == Mode::Countdown || app.panel_anim.is_some_and(|t| t.elapsed() < PANEL_ANIM) {
        subs.push(iced::time::every(Duration::from_millis(16)).map(|_| Message::Tick));
    }
    Subscription::batch(subs)
}

/// Turn a Unix signal into a message stream.
fn signal_messages(
    kind: tokio::signal::unix::SignalKind,
    message: fn() -> Message,
) -> impl futures_util::Stream<Item = Message> {
    futures_util::stream::unfold(
        None::<tokio::signal::unix::Signal>,
        move |mut listener| async move {
            if listener.is_none() {
                match tokio::signal::unix::signal(kind) {
                    Ok(l) => listener = Some(l),
                    Err(_) => std::future::pending::<()>().await,
                }
            }
            listener.as_mut()?.recv().await?;
            Some((message(), listener))
        },
    )
}

/// SIGUSR1 → stop the running recording (or countdown). This is how the
/// hidden recorder is reached: `--stop`, a relaunch, the Super+Shift+S
/// shortcut, and the panel indicator all send it.
fn stop_signals() -> impl futures_util::Stream<Item = Message> {
    signal_messages(tokio::signal::unix::SignalKind::user_defined1(), || {
        Message::StopRequested
    })
}

/// SIGUSR2 → toggle pause; sent by the panel indicator's menu.
fn pause_signals() -> impl futures_util::Stream<Item = Message> {
    signal_messages(tokio::signal::unix::SignalKind::user_defined2(), || {
        Message::PauseToggle
    })
}

/// SIGHUP → toggle recording; sent by `--record` and the panel applet.
fn record_signals() -> impl futures_util::Stream<Item = Message> {
    signal_messages(tokio::signal::unix::SignalKind::hangup(), || {
        Message::RecordToggleRequested
    })
}

/// SIGTERM → quit, finalizing first. Without a handler the default action
/// kills us outright, so logout or shutdown mid-recording leaves a headerless
/// mp4 — the same bug as the Quit button, down a different path.
fn term_signals() -> impl futures_util::Stream<Item = Message> {
    signal_messages(tokio::signal::unix::SignalKind::terminate(), || {
        Message::Quit
    })
}

/// SIGINT → the same, for a dock started from a terminal and Ctrl+C'd.
fn interrupt_signals() -> impl futures_util::Stream<Item = Message> {
    signal_messages(tokio::signal::unix::SignalKind::interrupt(), || {
        Message::Quit
    })
}

/// The permission dialog belongs here, before the countdown — it used to
/// appear while the recording was already running, and land in the video.
fn request_recording(app: &mut App) -> Task<Message> {
    if app.recording.is_some() || app.pending_stream.is_some() {
        return Task::none();
    }
    app.generation += 1;
    let generation = app.generation;
    app.status = String::from("Preparing…");
    Task::perform(recorder::open_portal_stream(), move |result| {
        Message::PortalReady(
            generation,
            result.map(PendingStream::new).map_err(|e| e.to_string()),
        )
    })
}

fn begin_countdown(app: &mut App) -> Task<Message> {
    app.countdown = COUNTDOWN_SECONDS;
    app.countdown_tick_at = Instant::now();
    app.mode = Mode::Countdown;
    app.show_picker = false;
    app.status = String::from("Starting…");
    morph_soft(app)
}

/// Dropping is not enough: ashpd's `Session` has no `Drop` impl, so an
/// unclosed session keeps the compositor capturing until the app exits.
fn discard_pending(app: &mut App) -> Task<Message> {
    let Some(pending) = app.pending_stream.take() else {
        return Task::none();
    };
    let Some(stream) = pending.take() else {
        return Task::none();
    };
    Task::perform(stream.close(), |_| Message::PortalClosed)
}

/// Tear down the recording chrome: the region border overlay process and the
/// panel indicator.
fn end_recording_ui(app: &mut App) {
    if let Some(mut child) = app.overlay_child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    app.tray = None;
    app.tray_starting = false;
}

fn friendly_error(e: &str) -> String {
    let lower = e.to_lowercase();
    if lower.contains("cancelled") {
        String::from("Screen share was cancelled — press record to try again")
    } else if lower.contains("aborted") {
        String::from("Force-stopped")
    } else {
        format!("Error: {e}")
    }
}

fn start_recording(app: &mut App) -> Task<Message> {
    // The grant was obtained before the countdown; without it there is
    // nothing to record.
    let Some(stream) = app.pending_stream.take().and_then(|p| p.take()) else {
        app.mode = Mode::Dock;
        app.status = String::from("Screen share was not granted — press record to try again");
        return morph_soft(app);
    };

    let (started_tx, started_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (control_tx, control_rx) = mpsc::unbounded_channel();

    if app.mic_muted {
        let _ = control_tx.send(Control::SetMicMuted(true));
    }
    let generation = app.generation;
    let (tray_tx, _) = tokio::sync::watch::channel((0u64, false));
    app.recording = Some(Recording {
        stop: Some(stop_tx),
        control: control_tx,
        output: None,
        started_at: None,
        paused_at: None,
        paused_total: Duration::ZERO,
        final_seconds: None,
        stop_requested_at: None,
        aborting: false,
        generation,
        tray_tx,
    });
    app.status = String::from("Starting…");
    app.mode = Mode::Compact;
    app.show_picker = false;

    // Region recordings keep their border visible via a click-through
    // overlay process (input transparency is creation-time only).
    if app.target == Target::Region
        && let Some((region, _)) = app.region
        && let Ok(exe) = std::env::current_exe()
    {
        app.overlay_child = std::process::Command::new(exe)
            .args([
                "--overlay",
                &format!(
                    "{},{},{}x{}",
                    region.x, region.y, region.width, region.height
                ),
            ])
            .spawn()
            .ok();
    }

    let config = app.recording_config();
    Task::batch([
        morph_soft(app),
        Task::perform(
            async move {
                match started_rx.await {
                    Ok(output) => Message::Started(generation, output),
                    Err(_) => Message::Noop,
                }
            },
            |m| m,
        ),
        Task::perform(
            async move {
                Message::Finished(
                    generation,
                    recorder::record(config, stream, started_tx, stop_rx, control_rx)
                        .await
                        .map_err(|e| e.to_string()),
                )
            },
            |m| m,
        ),
    ])
}

/// Stop the active recording; a second request force-abandons a hung one.
fn request_stop(app: &mut App) -> Task<Message> {
    let Some(recording) = &mut app.recording else {
        return Task::none();
    };
    if let Some(stop) = recording.stop.take() {
        recording.final_seconds = Some(recording.seconds());
        recording.stop_requested_at = Some(Instant::now());
        let _ = stop.send(());
        app.status = String::from("Saving…");
        Task::none()
    } else if recording.aborting {
        Task::none()
    } else if recording
        .stop_requested_at
        .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
    {
        // Still inside the grace window: this is an impatient double-click,
        // not a rescue. Finalizing resolves by itself within seconds —
        // destroying the recording over it would lose real footage.
        Task::none()
    } else {
        // Deliberately does NOT clear `recording`: `recorder_hidden()` would
        // go false and the next frame would draw the dock while the pipeline
        // is still alive. `Finished` clears it once the pipeline is dead.
        recording.aborting = true;
        let _ = recording.control.send(Control::Abort);
        app.status = String::from("Force-stopping…");
        Task::perform(tokio::time::sleep(Duration::from_secs(2)), |_| {
            Message::ForceReveal
        })
    }
}

/// Save, clean up, and exit.
fn quit_now(app: &mut App) -> Task<Message> {
    end_recording_ui(app);
    app.config.save();
    let _ = std::fs::remove_file(crate::pid_path());
    std::process::exit(0);
}

async fn notify_saved(path: PathBuf) {
    use ashpd::desktop::notification::{Notification, NotificationProxy};
    let Ok(proxy) = NotificationProxy::new().await else {
        return;
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let _ = proxy
        .add_notification(
            "recording-saved",
            Notification::new("Recording saved").body(name.as_deref()),
        )
        .await;
}

/// "Saved to Videos" — the dash shows where, not the file name.
fn saved_status(recorded: &recorder::Recorded) -> String {
    if recorded.capture_lost {
        return String::from("Screen share ended early — saved what was recorded");
    }
    let folder = recorded
        .path
        .parent()
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("disk"));
    format!("Saved to {folder}")
}

fn update(app: &mut App, message: Message) -> Task<Message> {
    let task = update_message(app, message);
    // One place decides whether a panel surface should exist, so no handler
    // can leave a panel stranded over a mode that has none — and none of
    // them has to remember to close it.
    Task::batch([task, set_panel(app, wanted_panel(app))])
}

/// The panel the current state calls for. Panels belong to the resting dock:
/// recording, the countdown and region selection have none.
fn wanted_panel(app: &App) -> Option<Panel> {
    match app.mode {
        _ if app.dragging => None,
        Mode::Settings => Some(Panel::Settings),
        Mode::Dock if app.show_picker => Some(Panel::Picker),
        _ => None,
    }
}

/// Open, swap or close the panel surface, leaving the bar alone — which is
/// the whole point: a surface that never resizes cannot flash a stale buffer
/// at its new geometry. See docs/known-issues.md #2.
fn set_panel(app: &mut App, want: Option<Panel>) -> Task<Message> {
    if app.panel.map(|(_, kind)| kind) == want {
        return Task::none();
    }
    let mut tasks = Vec::new();
    if let Some((id, _)) = app.panel.take() {
        tasks.push(Task::done(Message::RemoveWindow(id)));
    }
    if let Some(kind) = want {
        let id = window::Id::unique();
        app.panel = Some((id, kind));
        // The reveal starts when the surface actually appears, not here, so
        // the animation is not half over before its first frame.
        app.panel_anim = None;
        app.panel_anim_pending = true;
        tasks.push(Task::done(Message::NewLayerShell {
            settings: app.panel_settings(kind),
            id,
        }));
    }
    Task::batch(tasks)
}

fn update_message(app: &mut App, message: Message) -> Task<Message> {
    match message {
        Message::RecordPressed => {
            if app.recording.is_some() {
                request_stop(app)
            } else {
                request_recording(app)
            }
        }
        Message::PortalReady(generation, result) => {
            // Hand an abandoned grant straight back, or capture continues.
            if generation != app.generation || app.recording.is_some() {
                if let Ok(pending) = result {
                    app.pending_stream = Some(pending);
                    return discard_pending(app);
                }
                return Task::none();
            }
            match result {
                Ok(pending) => {
                    app.pending_stream = Some(pending);
                    begin_countdown(app)
                }
                Err(e) => {
                    app.status = friendly_error(&e);
                    Task::none()
                }
            }
        }
        Message::PortalClosed => Task::none(),
        Message::StopRequested => {
            if app.recording.is_some() {
                request_stop(app)
            } else if app.mode == Mode::Countdown {
                cancel_countdown(app)
            } else {
                Task::none()
            }
        }
        Message::RecordToggleRequested => {
            if app.recording.is_some() {
                request_stop(app)
            } else if app.mode == Mode::Countdown {
                cancel_countdown(app)
            } else if matches!(app.mode, Mode::Dock | Mode::Settings) {
                request_recording(app)
            } else {
                Task::none()
            }
        }
        Message::AutoRecord => {
            app.autostart_record = false;
            if app.recording.is_none() && app.mode == Mode::Dock {
                request_recording(app)
            } else {
                Task::none()
            }
        }
        Message::CountdownTick => {
            if app.mode != Mode::Countdown {
                Task::none()
            } else if app.countdown > 1 {
                app.countdown -= 1;
                app.countdown_tick_at = Instant::now();
                Task::none()
            } else {
                start_recording(app)
            }
        }
        Message::CancelCountdown => cancel_countdown(app),
        Message::ForceReveal => {
            // Safety net only: the abort should already have come back as
            // `Finished`. If it did not, stop hiding the UI forever.
            if app.recording.as_ref().is_some_and(|r| r.aborting) {
                app.recording = None;
                end_recording_ui(app);
                app.mode = Mode::Dock;
                app.status = String::from("Force-stopped");
                morph_soft(app)
            } else {
                Task::none()
            }
        }
        Message::MorphNow => {
            // Content is blanked; safe to re-anchor for the current mode.
            let morph = match app.mode {
                Mode::RegionSelect | Mode::RegionReady => app.morph_fullscreen(),
                Mode::Countdown => app.morph_center(),
                _ => app.morph(),
            };
            Task::batch([
                morph,
                // Fallback in case the morph produced no size change.
                Task::perform(tokio::time::sleep(Duration::from_millis(250)), |_| {
                    Message::MorphBlankClear
                }),
            ])
        }
        Message::MorphBlankClear => {
            app.morph_blank = false;
            Task::none()
        }
        Message::PauseToggle => {
            if let Some(recording) = &mut app.recording {
                if let Some(since) = recording.paused_at.take() {
                    recording.paused_total += since.elapsed();
                    let _ = recording.control.send(Control::SetPaused(false));
                } else {
                    recording.paused_at = Some(Instant::now());
                    let _ = recording.control.send(Control::SetPaused(true));
                }
                recording
                    .tray_tx
                    .send_replace((recording.seconds(), recording.paused()));
            }
            Task::none()
        }
        Message::MicToggle => {
            app.mic_muted = !app.mic_muted;
            if let Some(recording) = &app.recording {
                let _ = recording.control.send(Control::SetMicMuted(app.mic_muted));
            }
            Task::none()
        }
        Message::SettingsToggle => {
            let opening = app.mode != Mode::Settings;
            app.mode = if opening { Mode::Settings } else { Mode::Dock };
            app.show_picker = false;
            let mut tasks = Vec::new();
            if opening {
                // The list is otherwise whatever existed at launch, so a
                // headset or USB mic plugged in since then never appears.
                // Enumerating blocks, so keep it off the UI thread.
                tasks.push(Task::perform(
                    async {
                        tokio::task::spawn_blocking(|| {
                            (recorder::list_devices(false), recorder::list_devices(true))
                        })
                        .await
                        .unwrap_or_default()
                    },
                    |(mics, outputs)| Message::DevicesRefreshed(mics, outputs),
                ));
            }
            Task::batch(tasks)
        }
        Message::DevicesRefreshed(mics, outputs) => {
            // An empty list means enumeration failed, not that the hardware
            // vanished — keep what we had rather than wiping the menus.
            if !mics.is_empty() {
                app.mics = mics;
            }
            if !outputs.is_empty() {
                app.outputs = outputs;
            }
            // A device that has been unplugged would still be named in the
            // config, and pulsesrc fails on a device that is not there. Fall
            // back to the system default instead.
            let mut changed = false;
            if let Some(name) = &app.config.mic_device
                && !app.mics.is_empty()
                && !app.mics.iter().any(|d| d.id == *name)
            {
                app.config.mic_device = None;
                changed = true;
            }
            if let Some(name) = &app.config.system_device
                && !app.outputs.is_empty()
                && !app.outputs.iter().any(|d| d.id == *name)
            {
                app.config.system_device = None;
                changed = true;
            }
            if changed {
                app.config.save();
            }
            Task::none()
        }
        Message::PickerToggle => {
            app.show_picker = !app.show_picker;
            if app.mode == Mode::Settings {
                app.mode = Mode::Dock;
            }
            Task::none()
        }
        Message::Quit => {
            // A second quit while already saving means the user (or the
            // session manager) is insisting. Stop waiting.
            if app.quitting {
                return quit_now(app);
            }
            // Exiting mid-recording skips EOS, leaving no mp4 header.
            if app.recording.is_some() {
                app.quitting = true;
                app.status = String::from("Saving before quit…");
                return Task::batch([
                    request_stop(app),
                    Task::perform(tokio::time::sleep(Duration::from_secs(10)), |_| {
                        Message::QuitNow
                    }),
                ]);
            }
            Task::batch([discard_pending(app), quit_now(app)])
        }
        Message::QuitNow => quit_now(app),

        Message::PickFullScreen => {
            app.target = Target::FullScreen;
            app.show_picker = false;
            Task::none()
        }
        Message::PickRegion => {
            app.mode = Mode::RegionSelect;
            app.show_picker = false;
            app.grab = None;
            morph_soft(app)
        }
        Message::TrayStarted(connection) => {
            if app.recording.is_some() {
                app.tray = Some(connection);
            }
            Task::none()
        }

        Message::MenuPicked(menu, index) => {
            menu_apply(app, menu, index);
            app.config.save();
            Task::none()
        }

        Message::RegionConfirm => request_recording(app),
        Message::RegionRedo => {
            app.mode = Mode::RegionSelect;
            app.grab = None;
            Task::none()
        }
        Message::RegionCancel => {
            app.region = None;
            if app.target == Target::Region {
                app.target = Target::FullScreen;
            }
            app.mode = Mode::Dock;
            morph_soft(app)
        }

        Message::DragStart => {
            // Panels close so the drag carries just the bar.
            app.show_picker = false;
            if app.mode == Mode::Settings {
                app.mode = Mode::Dock;
            }
            app.dragging = true;
            app.drag_live = false;
            app.drag_landing = false;
            app.drag_grab = None;
            app.drag_moved = false;
            app.drag_armed = false;
            app.drag_origin = app.pos;
            let (left, top, _, _) = app.bar_box();
            app.drag_bar_origin = Vector::new(left, top);
            let mut tasks = Vec::new();
            if let Some(old) = app.drag_surface.take() {
                tasks.push(Task::done(Message::RemoveWindow(old)));
            }
            let id = window::Id::unique();
            app.drag_surface = Some(id);
            tasks.push(Task::done(Message::NewLayerShell {
                settings: drag_settings(),
                id,
            }));
            // If the compositor never shows the drag surface, give up on the
            // drag rather than leave the bar unmovable.
            tasks.push(Task::perform(
                tokio::time::sleep(Duration::from_millis(500)),
                |_| Message::DragLiveCheck,
            ));
            Task::batch(tasks)
        }
        Message::DragLiveCheck => {
            if app.dragging && !app.drag_live {
                app.dragging = false;
                drop_drag_surface(app)
            } else {
                Task::none()
            }
        }
        Message::DragPlace => {
            if app.dragging && app.drag_armed {
                end_drag(app)
            } else {
                Task::none()
            }
        }
        Message::DragLanded(id) => {
            if app.drag_surface == Some(id) && !app.dragging {
                app.drag_landing = false;
                Task::perform(tokio::time::sleep(Duration::from_millis(100)), move |_| {
                    Message::DragSurfaceDone(id)
                })
            } else {
                Task::none()
            }
        }
        Message::DragSurfaceDone(id) => {
            if app.drag_surface == Some(id) && !app.dragging {
                app.drag_surface = None;
                Task::done(Message::RemoveWindow(id))
            } else {
                Task::none()
            }
        }

        Message::Started(generation, output) => {
            if let Some(recording) = &mut app.recording
                && recording.generation == generation
            {
                recording.output = Some(output);
                recording.started_at = Some(Instant::now());
                app.status = String::from("Recording");
            }
            Task::none()
        }
        Message::Tick => {
            if let Some(recording) = &app.recording {
                recording
                    .tray_tx
                    .send_replace((recording.seconds(), recording.paused()));
                // The indicator registers once frames are actually rolling.
                if app.tray.is_none() && !app.tray_starting && recording.started_at.is_some() {
                    app.tray_starting = true;
                    let updates = recording.tray_tx.subscribe();
                    return Task::perform(crate::tray::start(updates), |result| match result {
                        Ok(connection) => Message::TrayStarted(connection),
                        Err(_) => Message::Noop,
                    });
                }
            }
            Task::none()
        }
        Message::Finished(generation, result) => {
            let current = app
                .recording
                .as_ref()
                .is_some_and(|r| r.generation == generation);
            if current {
                app.recording = None;
                app.mode = Mode::Dock;
                let mut tasks = vec![morph_soft(app)];
                end_recording_ui(app);
                match result {
                    Ok(recorded) => {
                        app.status = saved_status(&recorded);
                        tasks.push(Task::perform(notify_saved(recorded.path), |_| {
                            Message::Noop
                        }));
                    }
                    Err(e) => {
                        // The dash only has room for a short friendly line.
                        eprintln!("cosmic-recorder: recording failed: {e}");
                        app.status = friendly_error(&e);
                    }
                }
                if app.quitting {
                    return quit_now(app);
                }
                Task::batch(tasks)
            } else if app.recording.is_none() {
                // A force-stopped session finished after all; report quietly.
                app.status = match result {
                    Ok(recorded) => saved_status(&recorded),
                    Err(e) => friendly_error(&e),
                };
                Task::none()
            } else {
                Task::none()
            }
        }

        Message::IcedEvent(id, ev) => on_event(app, id, ev),
        Message::Noop => Task::none(),
        _ => Task::none(),
    }
}

/// Back to the dock, handing the unused portal grant back to the compositor.
fn cancel_countdown(app: &mut App) -> Task<Message> {
    app.mode = Mode::Dock;
    app.status = String::from("Ready to record");
    Task::batch([discard_pending(app), morph_soft(app)])
}

fn on_event(app: &mut App, id: window::Id, ev: Event) -> Task<Message> {
    match ev {
        Event::Window(iced::window::Event::Opened { .. } | iced::window::Event::Resized(_))
            if app.panel.is_some_and(|(panel, _)| panel == id) =>
        {
            if app.panel_anim_pending {
                app.panel_anim = Some(Instant::now());
                app.panel_anim_pending = false;
            }
            Task::none()
        }
        Event::Window(
            iced::window::Event::Opened { size, .. } | iced::window::Event::Resized(size),
        ) if app.drag_surface == Some(id) => {
            if app.dragging {
                app.drag_live = true;
                app.screen = (size.width as u32, size.height as u32);
            }
            Task::none()
        }
        Event::Window(iced::window::Event::Resized(size)) if id == app.bar => {
            let size = (size.width as u32, size.height as u32);
            // A late resize from an earlier small morph must not be mistaken
            // for fullscreen: it would clobber the stored screen size.
            let fullscreen = size.0 as f32 >= app.screen.0 as f32 * 0.7
                && size.1 as f32 >= app.screen.1 as f32 * 0.7;
            // A resize landing means any two-phase morph is complete.
            app.morph_blank = false;
            if fullscreen && matches!(app.mode, Mode::RegionSelect | Mode::RegionReady) {
                // The overlay covers the output, so this is also the
                // truest screen size — correct boot-time detection.
                app.overlay_size = Some(size);
                app.screen = size;
            }
            Task::none()
        }
        Event::Mouse(mouse::Event::CursorMoved { position }) => {
            app.cursor = position;
            let global = if app.drag_surface == Some(id) {
                Some(position)
            } else if id == app.bar {
                Some(position + app.drag_bar_origin)
            } else {
                None
            };
            if app.dragging
                && app.drag_live
                && let Some(position) = global
            {
                let (left, top, w, h) = app.bar_box();
                let (sw, sh) = (app.screen.0 as f32, app.screen.1 as f32);
                let grab = *app
                    .drag_grab
                    .get_or_insert_with(|| Vector::new(position.x - left, position.y - top));
                app.pos.0 = (position.x - grab.x + w / 2.0).clamp(0.0, sw);
                app.pos.1 = (sh - (position.y - grab.y) - h).clamp(0.0, sh);
                let traveled =
                    (app.pos.0 - app.drag_origin.0).abs() + (app.pos.1 - app.drag_origin.1).abs();
                if traveled > DRAG_PLACE_THRESHOLD {
                    app.drag_moved = true;
                }
            }
            Task::none()
        }
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if app.dragging => {
            if app.drag_moved {
                // A real hold-drag: drop where it was released.
                end_drag(app)
            } else {
                // A clean click: the bar now follows the cursor freely and
                // the next click places it (no button held — no compositor
                // grab to fight, so the motion is smooth everywhere).
                app.drag_armed = true;
                Task::none()
            }
        }
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        }) if app.dragging => {
            app.pos = app.drag_origin;
            drop_bar(app)
        }
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            if app.mode == Mode::RegionSelect =>
        {
            app.grab = Some(app.cursor);
            Task::none()
        }
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            if app.mode == Mode::RegionSelect =>
        {
            let Some(grab) = app.grab.take() else {
                return Task::none();
            };
            let (origin, size) = drag_rect(grab, app.cursor);
            if size.0 >= MIN_DRAG && size.1 >= MIN_DRAG {
                app.region = Some((
                    Region {
                        x: origin.x.max(0.0) as u32,
                        y: origin.y.max(0.0) as u32,
                        width: size.0 as u32,
                        height: size.1 as u32,
                    },
                    app.overlay_size.or(Some(app.screen)),
                ));
                app.target = Target::Region;
                // Keep the selection highlighted until record/redraw/cancel.
                app.mode = Mode::RegionReady;
            }
            Task::none()
        }
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right))
            if app.mode == Mode::RegionSelect =>
        {
            app.mode = Mode::Dock;
            app.grab = None;
            morph_soft(app)
        }
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        }) if app.mode == Mode::RegionSelect => {
            app.mode = Mode::Dock;
            app.grab = None;
            morph_soft(app)
        }
        // Esc / right-click on the kept selection: back to the dock, the
        // selection itself stays chosen (the capture chip shows it).
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right))
            if app.mode == Mode::RegionReady =>
        {
            app.mode = Mode::Dock;
            morph_soft(app)
        }
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        }) if app.mode == Mode::RegionReady => {
            app.mode = Mode::Dock;
            morph_soft(app)
        }
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        }) if app.mode == Mode::Countdown => cancel_countdown(app),
        _ => Task::none(),
    }
}

fn save_dir_options() -> Vec<PathBuf> {
    let mut options: Vec<PathBuf> = [
        dirs::video_dir(),
        dirs::picture_dir(),
        dirs::download_dir(),
        dirs::home_dir(),
    ]
    .into_iter()
    .flatten()
    .collect();
    options.dedup();
    options
}

fn dir_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("Home"))
}

fn menu_options(app: &App, menu: Menu) -> Vec<MenuOption> {
    let labels: Vec<String> = match menu {
        Menu::Mic => std::iter::once(String::from("Default mic"))
            .chain(device_labels(&app.mics))
            .collect(),
        Menu::System => std::iter::once(String::from("System default"))
            .chain(device_labels(&app.outputs))
            .collect(),
        Menu::Mix => ["No audio", "Mic only", "System only", "Mic + system"]
            .map(String::from)
            .to_vec(),
        Menu::Profile => ["Balanced", "High", "Maximum"].map(String::from).to_vec(),
        Menu::FrameRate => ["30 fps", "60 fps"].map(String::from).to_vec(),
        Menu::Quality => ["Native", "1080p", "720p"].map(String::from).to_vec(),
        Menu::SaveDir => save_dir_options().iter().map(|p| dir_label(p)).collect(),
        Menu::ShowUi => ["Hidden", "Visible"].map(String::from).to_vec(),
        Menu::Accent => ["COSMIC theme", "Cosmo red"].map(String::from).to_vec(),
    };
    labels
        .into_iter()
        .enumerate()
        .map(|(index, label)| MenuOption { index, label })
        .collect()
}

fn menu_current(app: &App, menu: Menu) -> usize {
    match menu {
        Menu::Mic => app
            .config
            .mic_device
            .as_ref()
            .and_then(|name| app.mics.iter().position(|d| d.id == *name))
            .map_or(0, |i| i + 1),
        Menu::System => app
            .config
            .system_device
            .as_ref()
            .and_then(|name| app.outputs.iter().position(|d| d.id == *name))
            .map_or(0, |i| i + 1),
        Menu::Mix => match app.config.mix {
            SoundMix::None => 0,
            SoundMix::Mic => 1,
            SoundMix::System => 2,
            SoundMix::MicAndSystem => 3,
        },
        Menu::Profile => match app.config.profile {
            RecordingProfile::Balanced => 0,
            RecordingProfile::High => 1,
            RecordingProfile::Maximum => 2,
        },
        Menu::FrameRate => match app.config.framerate {
            FrameRate::Fps30 => 0,
            FrameRate::Fps60 => 1,
        },
        Menu::Quality => match app.config.quality {
            Quality::Native => 0,
            Quality::P1080 => 1,
            Quality::P720 => 2,
        },
        Menu::SaveDir => app
            .config
            .save_dir
            .as_ref()
            .and_then(|dir| save_dir_options().iter().position(|o| o == dir))
            .unwrap_or(0),
        Menu::ShowUi => app.config.show_recorder as usize,
        Menu::Accent => app.config.classic_accent as usize,
    }
}

fn menu_apply(app: &mut App, menu: Menu, index: usize) {
    match menu {
        Menu::Mic => {
            app.config.mic_device = index
                .checked_sub(1)
                .and_then(|i| app.mics.get(i))
                .map(|device| device.id.clone());
        }
        Menu::System => {
            app.config.system_device = index
                .checked_sub(1)
                .and_then(|i| app.outputs.get(i))
                .map(|device| device.id.clone());
        }
        Menu::Mix => {
            app.config.mix = match index {
                0 => SoundMix::None,
                1 => SoundMix::Mic,
                2 => SoundMix::System,
                _ => SoundMix::MicAndSystem,
            };
        }
        Menu::Profile => {
            app.config.profile = match index {
                0 => RecordingProfile::Balanced,
                1 => RecordingProfile::High,
                _ => RecordingProfile::Maximum,
            };
        }
        Menu::FrameRate => {
            app.config.framerate = if index == 0 {
                FrameRate::Fps30
            } else {
                FrameRate::Fps60
            };
        }
        Menu::Quality => {
            app.config.quality = match index {
                0 => Quality::Native,
                1 => Quality::P1080,
                _ => Quality::P720,
            };
        }
        Menu::SaveDir => {
            app.config.save_dir = save_dir_options().into_iter().nth(index);
        }
        Menu::ShowUi => app.config.show_recorder = index == 1,
        Menu::Accent => {
            app.config.classic_accent = index == 1;
            apply_accent(&app.config);
        }
    }
}

/// Drop the bar at its current position and remember it across restarts.
fn end_drag(app: &mut App) -> Task<Message> {
    app.config.dock_pos = Some(app.pos);
    app.config.save();
    drop_bar(app)
}

/// Move the bar surface, still hidden, to where the drag surface shows the
/// bar; then show it there, and only then take the drag surface away. Its
/// size does not change, so there is no stale buffer to flash, and the bar
/// is on screen at the drop point throughout.
fn drop_bar(app: &mut App) -> Task<Message> {
    let landing = app.drag_live;
    app.dragging = false;
    app.drag_live = false;
    app.drag_armed = false;
    app.drag_grab = None;
    let Some(id) = app.drag_surface.filter(|_| landing) else {
        return Task::batch([app.morph(), drop_drag_surface(app)]);
    };
    app.drag_landing = true;
    Task::batch([
        app.morph(),
        Task::perform(tokio::time::sleep(Duration::from_millis(60)), move |_| {
            Message::DragLanded(id)
        }),
    ])
}

fn drop_drag_surface(app: &mut App) -> Task<Message> {
    match app.drag_surface.take() {
        Some(id) => Task::done(Message::RemoveWindow(id)),
        None => Task::none(),
    }
}

/// The surface a drag happens on: the whole output, above everything, with
/// the keyboard so Esc can cancel.
fn drag_settings() -> NewLayerShellSettings {
    NewLayerShellSettings {
        size: None,
        layer: Layer::Overlay,
        anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
        exclusive_zone: Some(-1),
        margin: Some((0, 0, 0, 0)),
        keyboard_interactivity: KeyboardInteractivity::Exclusive,
        output_option: OutputOption::Active,
        events_transparent: false,
        namespace: None,
    }
}

/// A resize makes the compositor flash the previous buffer at the new
/// geometry. So: commit a transparent frame, then resize, so the flashed
/// buffer is empty air. See docs/known-issues.md #2.
fn morph_soft(app: &mut App) -> Task<Message> {
    app.morph_blank = true;
    Task::perform(tokio::time::sleep(Duration::from_millis(35)), |_| {
        Message::MorphNow
    })
}

fn drag_rect(a: Point, b: Point) -> (Point, (f32, f32)) {
    (
        Point::new(a.x.min(b.x), a.y.min(b.y)),
        ((a.x - b.x).abs(), (a.y - b.y).abs()),
    )
}

fn style(app: &App, _theme: &iced::Theme) -> iced::theme::Style {
    iced::theme::Style {
        // The drag veil is the window clear color: it reliably covers the
        // whole fullscreen surface, which a widget background did not.
        // RegionReady draws its own veils so the selection stays clear.
        background_color: if app.mode == Mode::RegionSelect && !app.morph_blank {
            Color::from_rgba(0.0, 0.0, 0.0, 0.35)
        } else {
            Color::TRANSPARENT
        },
        text_color: theme::TEXT,
    }
}

fn view(app: &App, id: window::Id) -> Element<'_, Message> {
    if let Some((panel, kind)) = app.panel
        && panel == id
    {
        return panel_view(app, kind);
    }
    if app.drag_surface == Some(id) {
        return drag_overlay(app);
    }
    if id != app.bar {
        return Space::new().width(Length::Fill).height(Length::Fill).into();
    }
    // Around every mode morph nothing is drawn: whatever stale buffer the
    // compositor briefly shows at the new geometry is fully transparent, so
    // the UI can blink but never flash or shake somewhere else.
    if app.morph_blank || (app.dragging && app.drag_live) || app.drag_landing {
        return Space::new().width(Length::Fill).height(Length::Fill).into();
    }
    match app.mode {
        Mode::RegionSelect => region_overlay(app),
        Mode::RegionReady => region_ready_overlay(app),
        Mode::Countdown => countdown_card(app),
        Mode::Compact if app.recorder_hidden() => {
            Space::new().width(Length::Fill).height(Length::Fill).into()
        }
        Mode::Compact => stack_items(app, vec![compact_pill(app)]),
        Mode::Dock | Mode::Settings => stack_items(app, vec![dock_bar(app)]),
    }
}

/// The panel surface: the panel alone, hugging the edge the bar is on, with
/// the rest of the surface left as dropdown headroom.
fn panel_view(app: &App, kind: Panel) -> Element<'_, Message> {
    if app.dragging {
        return Space::new().width(Length::Fill).height(Length::Fill).into();
    }
    let content = match kind {
        Panel::Settings => settings_panel(app),
        Panel::Picker => picker_row(app),
    };
    stack_items(
        app,
        vec![reveal(app, content, app.s(kind.content_height()))],
    )
}

/// The panel grows out of the dock's edge, clipped, with a cubic ease-out.
fn reveal<'a>(app: &App, panel: Element<'a, Message>, full_height: f32) -> Element<'a, Message> {
    let Some(started) = app.panel_anim else {
        return panel;
    };
    let t = started.elapsed().as_secs_f32() / PANEL_ANIM.as_secs_f32();
    if t >= 1.0 {
        return panel;
    }
    let eased = 1.0 - (1.0 - t).powi(3);
    container(panel)
        .height(full_height * eased)
        .align_y(app.bar_edge())
        .clip(true)
        .into()
}

/// Stack floating pieces horizontally centered, hugging the edge the surface
/// is anchored to (bottom normally, top when panels open downward).
fn stack_items<'a>(app: &App, items: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let mut col = column![].spacing(app.s(10.0)).align_x(Alignment::Center);
    for item in items {
        col = col.push(item);
    }
    container(col)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Alignment::Center)
        .align_y(app.bar_edge())
        .into()
}

/// The bar drawn at the cursor inside the fullscreen drag surface.
fn drag_overlay(app: &App) -> Element<'_, Message> {
    let (left, top, w, h) = app.bar_box();

    let bar = if app.mode == Mode::Compact {
        compact_pill(app)
    } else {
        dock_bar(app)
    };
    let hint: Element<_> = if app.drag_armed {
        container(
            text("move · click to place · Esc to cancel")
                .size(app.s(10.0))
                .font(theme::BODY)
                .color(theme::TEXT_MUTED),
        )
        .padding([app.s(5.0), app.s(10.0)])
        .style(theme::glass_card(app.scale))
        .into()
    } else {
        Space::new().into()
    };
    let placed = column![
        Space::new().height(top),
        row![
            Space::new().width(left),
            column![
                container(bar)
                    .width(w)
                    .height(h)
                    .align_x(Alignment::Center)
                    .align_y(app.bar_edge()),
                container(hint).width(w).align_x(Alignment::Center),
            ]
            .spacing(app.s(8.0)),
        ],
    ];
    // The bar here is a picture of the bar: a click places it rather than
    // pressing whichever of its buttons is under the cursor.
    stack![
        placed,
        mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
            .on_press(Message::DragPlace),
    ]
    .into()
}

/// A grip that drags the whole surface around the screen.
fn drag_handle(app: &App, width: f32, height: f32) -> Element<'static, Message> {
    let dot = || {
        container(Space::new().width(app.s(3.0)).height(app.s(3.0))).style(theme::fill(
            Color::from_rgba(1.0, 1.0, 1.0, 0.53),
            app.s(2.0),
        ))
    };
    let dots = column![dot(), dot(), dot(), dot()]
        .spacing(app.s(4.0))
        .align_x(Alignment::Center);
    mouse_area(
        container(dots)
            .width(app.s(width))
            .height(app.s(height))
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(theme::handle(app.scale)),
    )
    .on_press(Message::DragStart)
    .into()
}

fn icon_chip(app: &App, glyph: char, msg: Message, active: bool) -> Element<'static, Message> {
    button(
        container(icon(glyph, app.s(18.0)))
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .style(theme::chip(app.scale, active))
    .width(app.s(42.0))
    .height(app.s(42.0))
    .on_press(msg)
    .into()
}

fn dock_bar(app: &App) -> Element<'_, Message> {
    let s = |v: f32| app.s(v);

    let record_icon: Element<_> = if app.is_recording() {
        container(Space::new().width(s(15.0)).height(s(15.0)))
            .style(theme::fill(Color::WHITE, s(3.0)))
            .into()
    } else {
        container(Space::new().width(s(18.0)).height(s(18.0)))
            .style(theme::ring(Color::WHITE, s(2.0).max(2.0), s(9.0)))
            .into()
    };
    let record = button(
        container(record_icon)
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .style(theme::record_button(s(11.0)))
    .width(s(48.0))
    .height(s(48.0))
    .on_press(Message::RecordPressed);

    let text_stack = column![
        text("Cosmic")
            .size(s(13.0))
            .font(theme::BRAND)
            .color(theme::TEXT),
        text(app.status.clone())
            .size(s(10.0))
            .font(theme::BODY)
            .color(theme::TEXT_MUTED),
    ]
    .spacing(s(2.0))
    .width(Length::Fill);

    let capture = button(
        row![
            icon(icons::MONITOR, s(16.0)),
            text(app.target_label()).size(s(10.0)).font(theme::MONO),
        ]
        .spacing(s(7.0))
        .align_y(Alignment::Center),
    )
    .style(theme::chip(
        app.scale,
        app.show_picker || app.target != Target::FullScreen,
    ))
    .padding([s(12.0), s(12.0)])
    .height(s(42.0))
    .on_press(Message::PickerToggle);

    let bar = row![
        drag_handle(app, 22.0, 44.0),
        record,
        text_stack,
        icon_chip(
            app,
            if app.mic_muted {
                icons::MIC_OFF
            } else {
                icons::MIC
            },
            Message::MicToggle,
            !app.mic_muted && app.config.mix != SoundMix::None,
        ),
        capture,
        icon_chip(
            app,
            icons::SETTINGS,
            Message::SettingsToggle,
            app.mode == Mode::Settings
        ),
        icon_chip(app, icons::X, Message::Quit, false),
    ]
    .spacing(s(10.0))
    .align_y(Alignment::Center);

    container(bar)
        .style(theme::dock(app.scale))
        .padding([s(8.0), s(10.0)])
        .width(s(DOCK_WIDTH))
        .into()
}

fn picker_row(app: &App) -> Element<'_, Message> {
    // Only real children go in the row — an empty placeholder would add a
    // phantom spacing gap and make the right padding look wider.
    let mut pills = row![
        icon_chip(
            app,
            icons::SCAN,
            Message::PickFullScreen,
            app.target == Target::FullScreen
        ),
        icon_chip(
            app,
            icons::SQUARE,
            Message::PickRegion,
            app.target == Target::Region
        ),
    ]
    .spacing(app.s(8.0))
    .align_y(Alignment::Center);
    if app.is_recording() {
        pills = pills.push(timer_badge(app, 10.0));
    }

    container(pills)
        .style(theme::picker(app.scale))
        .padding(app.s(8.0))
        .into()
}

fn timer_badge(app: &App, size: f32) -> Element<'_, Message> {
    let seconds = app.recording.as_ref().map_or(0, |r| r.seconds());
    let paused = app.recording.as_ref().is_some_and(|r| r.paused());
    let dot = container(Space::new().width(app.s(7.0)).height(app.s(7.0)))
        .style(theme::fill(theme::accent_color(), app.s(4.0)));
    let caption = if paused {
        format!("PAUSED {:02}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!("REC {:02}:{:02}", seconds / 60, seconds % 60)
    };
    container(
        row![
            dot,
            text(caption)
                .size(app.s(size))
                .font(theme::MONO)
                .color(theme::accent_color())
        ]
        .spacing(app.s(8.0))
        .align_y(Alignment::Center),
    )
    .style(theme::timer_chip(app.scale))
    .padding([app.s(7.0), app.s(13.0)])
    .into()
}

fn compact_pill(app: &App) -> Element<'_, Message> {
    let s = |v: f32| app.s(v);
    let stop_icon = container(Space::new().width(s(13.0)).height(s(13.0)))
        .style(theme::fill(Color::WHITE, s(3.0)));
    let stop = button(
        container(stop_icon)
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .style(theme::record_button(s(10.0)))
    .width(s(42.0))
    .height(s(42.0))
    .on_press(Message::RecordPressed);

    let paused = app.recording.as_ref().is_some_and(|r| r.paused());
    let pause_glyph = if paused { icons::PLAY } else { icons::PAUSE };
    let controls = row![
        drag_handle(app, 18.0, 40.0),
        stop,
        timer_badge(app, 11.0),
        icon_chip(app, pause_glyph, Message::PauseToggle, paused),
        icon_chip(
            app,
            if app.mic_muted {
                icons::MIC_OFF
            } else {
                icons::MIC
            },
            Message::MicToggle,
            false,
        ),
    ]
    .spacing(s(8.0))
    .align_y(Alignment::Center);

    container(controls)
        .style(theme::pill(app.scale))
        .padding([s(7.0), s(8.0)])
        .into()
}

/// The centered 3-2-1 card; recording starts after it, so it never appears
/// in the video.
fn countdown_card(app: &App) -> Element<'_, Message> {
    let s = |v: f32| app.s(v);
    let pop = (app.countdown_tick_at.elapsed().as_secs_f32() / 0.3).min(1.0);
    let eased = 1.0 - (1.0 - pop).powi(3);
    let number_size = s(46.0) + s(18.0) * (1.0 - eased);

    let number = container(
        text(app.countdown.to_string())
            .size(number_size)
            .font(theme::MONO)
            .color(theme::accent_color()),
    )
    .width(s(72.0))
    .height(s(72.0))
    .align_x(Alignment::Center)
    .align_y(Alignment::Center)
    .style(theme::timer_chip(app.scale));

    let content = row![
        number,
        column![
            text("Recording starts…")
                .size(s(15.0))
                .font(theme::BRAND)
                .color(theme::TEXT),
            text(app.stop_hint.clone())
                .size(s(10.0))
                .font(theme::BODY)
                .color(theme::TEXT_MUTED)
                .width(s(230.0)),
            button(text("Cancel").size(s(10.5)).font(theme::BODY_BOLD))
                .style(theme::chip(app.scale, false))
                .padding([s(6.0), s(14.0)])
                .on_press(Message::CancelCountdown),
        ]
        .spacing(s(7.0)),
    ]
    .spacing(s(16.0))
    .align_y(Alignment::Center);

    container(
        container(content)
            .padding([s(18.0), s(20.0)])
            .style(theme::glass_card(app.scale)),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .align_x(Alignment::Center)
    .align_y(Alignment::Center)
    .into()
}

fn settings_panel(app: &App) -> Element<'_, Message> {
    let s = |v: f32| app.s(v);

    let section = |name: &'static str| {
        text(name)
            .size(s(9.0))
            .font(theme::MONO)
            .color(theme::TEXT_FAINT)
    };

    let setting_row =
        |glyph: char, name: &'static str, menu: Menu, active: bool| -> Element<'static, Message> {
            let options = menu_options(app, menu);
            let selected = options.get(menu_current(app, menu)).cloned();
            row![
                row![
                    icon(glyph, s(14.0)).color(theme::TEXT),
                    text(name)
                        .size(s(11.0))
                        .font(theme::BODY_BOLD)
                        .color(theme::TEXT),
                ]
                .spacing(s(8.0))
                .align_y(Alignment::Center)
                .width(Length::Fill),
                pick_list(options, selected, move |option: MenuOption| {
                    Message::MenuPicked(menu, option.index)
                })
                .style(theme::select(app.scale, active))
                .menu_style(theme::select_menu(app.scale))
                .font(theme::MONO)
                .text_size(s(10.5))
                .padding([s(5.0), s(9.0)]),
            ]
            .align_y(Alignment::Center)
            .into()
        };

    let mic_active = matches!(app.config.mix, SoundMix::Mic | SoundMix::MicAndSystem);
    let sys_active = matches!(app.config.mix, SoundMix::System | SoundMix::MicAndSystem);

    let audio = column![
        section("AUDIO SOURCES"),
        setting_row(icons::MIC, "Microphone", Menu::Mic, mic_active),
        setting_row(icons::VOLUME, "Desktop audio", Menu::System, sys_active),
        setting_row(
            icons::SLIDERS,
            "Sound mix",
            Menu::Mix,
            app.config.mix != SoundMix::None
        ),
        section("SAVING"),
        setting_row(icons::FOLDER, "Save to", Menu::SaveDir, false),
    ]
    .spacing(s(11.0))
    .width(Length::Fill);

    let capture = column![
        section("CAPTURE"),
        setting_row(
            icons::SLIDERS,
            "Profile",
            Menu::Profile,
            app.config.profile != RecordingProfile::Balanced
        ),
        setting_row(
            icons::PLAY,
            "Frame rate",
            Menu::FrameRate,
            app.config.framerate == FrameRate::Fps60
        ),
        setting_row(icons::MONITOR, "Resolution", Menu::Quality, false),
        section("RECORDER"),
        setting_row(
            if app.config.show_recorder {
                icons::EYE
            } else {
                icons::EYE_OFF
            },
            "In video",
            Menu::ShowUi,
            app.config.show_recorder,
        ),
        setting_row(
            icons::PALETTE,
            "Accent color",
            Menu::Accent,
            !app.config.classic_accent
        ),
    ]
    .spacing(s(11.0))
    // Its values are all short; device names, up to LABEL_LIMIT
    // characters, get the rest of the width.
    .width(s(220.0));

    let panel = column![
        row![
            text("Recorder settings")
                .size(s(18.0))
                .font(theme::BRAND)
                .color(theme::TEXT)
                .width(Length::Fill),
            button(icon(icons::X, s(16.0)))
                .style(theme::ghost)
                .padding(s(4.0))
                .on_press(Message::SettingsToggle),
        ]
        .align_y(Alignment::Center),
        row![audio, capture].spacing(s(24.0)),
    ]
    .spacing(s(11.0));

    container(panel)
        .style(theme::panel(app.scale))
        .padding([s(16.0), s(18.0)])
        .width(s(DOCK_WIDTH))
        .into()
}

fn region_overlay(app: &App) -> Element<'_, Message> {
    let content: Element<_> = match app.grab {
        Some(grab) => {
            let (origin, size) = drag_rect(grab, app.cursor);
            let marquee = container(Space::new().width(size.0).height(size.1))
                .style(theme::marquee(true, app.scale));
            column![
                Space::new().height(origin.y),
                row![Space::new().width(origin.x), marquee],
            ]
            .into()
        }
        None => container(
            text("Drag to select the area to record  ·  Esc or right-click to cancel")
                .size(app.s(15.0))
                .color(theme::TEXT),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into(),
    };

    container(content)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// Everything but the region is veiled; the badge sits under the region when
/// there is room, centered otherwise so it is never off-screen.
fn region_ready_overlay(app: &App) -> Element<'_, Message> {
    let s = |v: f32| app.s(v);
    let Some((region, _)) = app.region else {
        return Space::new().into();
    };
    let (x, y) = (region.x as f32, region.y as f32);
    let (w, h) = (region.width as f32, region.height as f32);
    let screen_h = app.screen.1 as f32;

    let badge = || -> Element<'static, Message> {
        let badge_dot = container(Space::new().width(s(7.0)).height(s(7.0)))
            .style(theme::fill(theme::accent_color(), s(4.0)));
        row![
            container(
                row![
                    badge_dot,
                    text(format!("{}×{} selected", region.width, region.height))
                        .size(s(12.0))
                        .font(theme::BODY_BOLD)
                        .color(theme::accent_color()),
                ]
                .spacing(s(8.0))
                .align_y(Alignment::Center),
            )
            .style(theme::timer_chip(app.scale))
            .padding([s(9.0), s(14.0)]),
            button(
                row![
                    container(Space::new().width(s(9.0)).height(s(9.0))).style(theme::ring(
                        Color::WHITE,
                        2.0,
                        s(5.0)
                    )),
                    text("Record").size(s(12.0)).font(theme::BODY_BOLD),
                ]
                .spacing(s(8.0))
                .align_y(Alignment::Center),
            )
            .style(theme::record_button(s(11.0)))
            .padding([s(9.0), s(16.0)])
            .on_press(Message::RegionConfirm),
            button(
                row![
                    icon(icons::ROTATE_CCW, s(13.0)),
                    text("Redraw").size(s(11.0)).font(theme::BODY_BOLD),
                ]
                .spacing(s(6.0))
                .align_y(Alignment::Center),
            )
            .style(theme::chip(app.scale, false))
            .padding([s(9.0), s(12.0)])
            .on_press(Message::RegionRedo),
            button(icon(icons::X, s(13.0)))
                .style(theme::chip(app.scale, false))
                .padding(s(9.0))
                .on_press(Message::RegionCancel),
        ]
        .spacing(s(10.0))
        .align_y(Alignment::Center)
        .into()
    };

    let badge_below = screen_h - (y + h) >= s(72.0);

    let bottom: Element<_> = if badge_below {
        container(badge())
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(iced::alignment::Vertical::Top)
            .padding(s(14.0))
            .style(theme::veil)
            .into()
    } else {
        container(Space::new())
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::veil)
            .into()
    };

    let layout: Element<_> = column![
        container(Space::new())
            .width(Length::Fill)
            .height(y)
            .style(theme::veil),
        row![
            container(Space::new())
                .width(x)
                .height(h)
                .style(theme::veil),
            container(Space::new())
                .width(w)
                .height(h)
                .style(theme::marquee(false, app.scale)),
            container(Space::new())
                .width(Length::Fill)
                .height(h)
                .style(theme::veil),
        ],
        bottom,
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into();

    if badge_below {
        layout
    } else {
        stack(vec![
            layout,
            container(badge())
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into(),
        ])
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(label: &str) -> AudioDevice {
        AudioDevice {
            id: label.to_owned(),
            label: label.to_owned(),
            is_default: false,
        }
    }

    /// The real names on the development machine. Both mics share a 48-char
    /// prefix, so truncating without stripping renders them identically and
    /// the earpiece mic becomes unpickable.
    #[test]
    fn devices_sharing_a_prefix_stay_distinguishable() {
        let mics = [
            device("Cannon Point-LP High Definition Audio Controller Headphones Stereo Microphone"),
            device("Cannon Point-LP High Definition Audio Controller Digital Microphone"),
        ];
        let labels = device_labels(&mics);
        assert_ne!(labels[0], labels[1], "got {labels:?}");
        assert!(labels[0].starts_with("Headphone"), "{labels:?}");
        assert!(labels[1].starts_with("Digital"), "{labels:?}");
    }

    #[test]
    fn four_outputs_sharing_a_prefix_all_differ() {
        let outputs: Vec<AudioDevice> = [
            "Cannon Point-LP High Definition Audio Controller Speaker",
            "Cannon Point-LP High Definition Audio Controller HDMI / DisplayPort 1 Output",
            "Cannon Point-LP High Definition Audio Controller HDMI / DisplayPort 2 Output",
            "Cannon Point-LP High Definition Audio Controller HDMI / DisplayPort 3 Output",
        ]
        .iter()
        .map(|l| device(l))
        .collect();
        let labels = device_labels(&outputs);
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "collided: {labels:?}");
    }

    #[test]
    fn every_label_fits_the_select() {
        let mics = [device(&"x".repeat(200)), device("short one here")];
        for label in device_labels(&mics) {
            assert!(label.chars().count() <= LABEL_LIMIT, "{label}");
        }
    }

    #[test]
    fn a_single_device_keeps_its_name() {
        let one = [device("Digital Microphone")];
        assert_eq!(device_labels(&one), vec!["Digital Microphone"]);
    }

    #[test]
    fn stripping_never_empties_a_label() {
        // Identical names: stripping must stop while a word remains.
        let same = [device("Built-in Audio"), device("Built-in Audio")];
        for label in device_labels(&same) {
            assert!(!label.is_empty());
        }
    }
}
