//! `--overlay X,Y,WxH`: a fullscreen, click-through layer surface that draws
//! only the recorded region's border while a region recording runs. It is a
//! separate process because input transparency (`events_transparent`) can
//! only be set when the surface is created, and the main app's surface needs
//! input. The recorder spawns it on start and kills it on stop.

use anyhow::Result;
use iced::widget::{Space, column, container, row};
use iced::{Color, Element, Task};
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

/// Exit if the recorder that spawned us goes away.
///
/// The overlay is click-through and has no controls, so an orphaned one draws
/// a red rectangle on the screen that the user cannot dismiss. `PDEATHSIG`
/// covers a crash; the poll covers the cases it does not (it is delivered on
/// the death of the spawning *thread*, not the process).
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
    .style(|_state: &Overlay, _theme: &iced::Theme| iced::theme::Style {
        background_color: Color::TRANSPARENT,
        text_color: theme::TEXT,
    })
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

fn view(overlay: &Overlay) -> Element<'_, Message> {
    // The border sits entirely OUTSIDE the recorded rectangle (videocrop
    // keeps only the region's own pixels, and its even-rounding only ever
    // shrinks), so it is visible on screen but never in the video.
    const GAP: f32 = 4.0;
    const BORDER: f32 = 3.0;
    let r = overlay.region;
    let x = (r.x as f32 - GAP - BORDER).max(0.0);
    let y = (r.y as f32 - GAP - BORDER).max(0.0);
    let w = r.width as f32 + 2.0 * (GAP + BORDER);
    let h = r.height as f32 + 2.0 * (GAP + BORDER);
    let frame = container(Space::new().width(w).height(h)).style(|_: &iced::Theme| {
        iced::widget::container::Style {
            border: iced::Border {
                color: theme::accent_color(),
                width: BORDER,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    });
    column![Space::new().height(y), row![Space::new().width(x), frame]].into()
}
