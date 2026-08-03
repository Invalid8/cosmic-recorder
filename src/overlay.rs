//! `--overlay X,Y,WxH`: a fullscreen click-through surface drawing the
//! recorded region's border. A separate process because `events_transparent`
//! is creation-time only and the main surface needs input.

use anyhow::Result;
use iced::widget::{Space, column, container, row, stack};
use iced::{Color, Element, Length, Task};
use iced_layershell::application;
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer};
use iced_layershell::settings::{LayerShellSettings, Settings};
use iced_layershell::to_layer_message;

use crate::recorder::Region;
use crate::theme;

#[to_layer_message]
#[derive(Debug, Clone)]
enum Message {
    Noop,
}

struct Overlay {
    region: Region,
}

/// An orphan draws an undismissable rectangle. PDEATHSIG covers a crash; the
/// poll covers what it misses (it fires on the spawning *thread*'s death).
fn exit_with_parent() {
    // SAFETY: prctl(PR_SET_PDEATHSIG) only arranges a signal for this process.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    }
    let parent = std::os::unix::process::parent_id();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if !std::path::Path::new(&format!("/proc/{parent}")).exists() {
                std::process::exit(0);
            }
        }
    });
}

pub fn run(region: Region) -> Result<()> {
    exit_with_parent();
    // The border color follows the same accent as the main app.
    crate::app::apply_accent(&crate::config::AppConfig::load());
    application(
        move || Overlay { region },
        || String::from("cosmic-recorder-overlay"),
        |_state: &mut Overlay, _msg: Message| Task::<Message>::none(),
        view,
    )
    .style(
        |_state: &Overlay, _theme: &iced::Theme| iced::theme::Style {
            background_color: Color::TRANSPARENT,
            text_color: theme::TEXT,
        },
    )
    .settings(Settings {
        layer_settings: LayerShellSettings {
            anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
            layer: Layer::Top,
            size: None,
            margin: (0, 0, 0, 0),
            keyboard_interactivity: KeyboardInteractivity::None,
            events_transparent: true,
            ..Default::default()
        },
        ..Default::default()
    })
    .run()
    .map_err(|e| anyhow::anyhow!("overlay error: {e:?}"))
}

const GAP: f32 = 4.0;
const BORDER: f32 = 3.0;

/// One edge bar, positioned by leading spacers.
///
/// Each bar fills the surface so that `stack` — which takes its size from the
/// *first* layer — does not clip the later ones. Without this only the top edge
/// was drawn: the stack ended a few pixels below it and the other three were
/// laid out past its bounds.
fn bar(x: f32, y: f32, w: f32, h: f32) -> Element<'static, Message> {
    column![
        Space::new().height(y),
        row![
            Space::new().width(x),
            container(Space::new().width(w).height(h))
                .style(theme::fill(theme::accent_color(), 1.0)),
        ],
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// The four edges of the border, drawn individually.
///
/// A single bordered box clamped to the screen put the border *inside* the
/// recorded rectangle whenever the region sat within `GAP + BORDER` of a screen
/// edge — so it ended up in the video, which is the one thing this must never
/// do. Each edge is now drawn only where there is room outside the region.
fn view(overlay: &Overlay) -> Element<'_, Message> {
    let screen = crate::outputs::logical_size();
    let (sw, sh) = (screen.0 as f32, screen.1 as f32);
    let r = overlay.region;
    let (rx, ry) = (r.x as f32, r.y as f32);
    let (rw, rh) = (r.width as f32, r.height as f32);

    // Outer edge of the border on each side, and whether it fits on screen.
    let left = rx - GAP - BORDER;
    let top = ry - GAP - BORDER;
    let right = rx + rw + GAP;
    let bottom = ry + rh + GAP;

    let span_x = (left.max(0.0), (right + BORDER).min(sw) - left.max(0.0));
    let mut edges: Vec<Element<Message>> = Vec::new();
    if top >= 0.0 {
        edges.push(bar(span_x.0, top, span_x.1, BORDER));
    }
    if bottom + BORDER <= sh {
        edges.push(bar(span_x.0, bottom, span_x.1, BORDER));
    }
    if left >= 0.0 {
        edges.push(bar(left, ry - GAP, BORDER, rh + 2.0 * GAP));
    }
    if right + BORDER <= sw {
        edges.push(bar(right, ry - GAP, BORDER, rh + 2.0 * GAP));
    }
    stack(edges).width(Length::Fill).height(Length::Fill).into()
}
