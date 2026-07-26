//! Recording indicator in the panel's status area, via the
//! StatusNotifierItem protocol (COSMIC's status-area applet speaks it).
//!
//! The item is a live pixmap — a red dot with the elapsed timer beside it,
//! redrawn every second — and its menu offers Pause/Resume and Stop. It
//! exists only while a recording runs. Actions reach the app through the
//! same signal paths as `--stop`: SIGUSR1 stops, SIGUSR2 toggles pause.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Structure, Value};

/// Deliver a signal to ourselves, which the app picks up through the same
/// subscriptions `cosmic-recorder --stop` reaches it by.
///
/// This used to fork a `kill` process — one zombie per menu click, since the
/// child was never reaped, plus a dependency on a `kill` binary in PATH.
fn signal_self(signal: i32) {
    // SAFETY: `raise` only ever delivers a signal to the calling process.
    unsafe {
        libc::raise(signal);
    }
}

// ── the icon: a clean square — red dot recording, amber pause bars ───────
// (status-area applets render square icons; a wide dot+timer pixmap gets
// squeezed, so the live timer lives in the menu instead)

/// ARGB32 (network byte order) 24×24 pixmap.
fn render_pixmap(paused: bool) -> (i32, i32, Vec<u8>) {
    const S: i32 = 24;
    let mut px = vec![0u8; (S * S * 4) as usize];
    let mut put = |x: i32, y: i32, rgba: [u8; 4]| {
        if (0..S).contains(&x) && (0..S).contains(&y) {
            let i = ((y * S + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&rgba);
        }
    };
    if paused {
        // Amber pause bars. [A, R, G, B].
        let amber = [0xFF, 0xFF, 0xB3, 0x30];
        for y in 5..19 {
            for x in 7..10 {
                put(x, y, amber);
            }
            for x in 14..17 {
                put(x, y, amber);
            }
        }
    } else {
        // Red dot with a soft edge.
        let c = (S as f32 - 1.0) / 2.0;
        let r = 8.0;
        for y in 0..S {
            for x in 0..S {
                let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
                if d <= r {
                    let alpha = ((r - d).min(1.5) / 1.5 * 255.0) as u8;
                    put(x, y, [alpha, 0xFF, 0x3B, 0x30]);
                }
            }
        }
    }
    (S, S, px)
}

fn timer_label(seconds: u64, paused: bool) -> String {
    format!(
        "{} {:02}:{:02}",
        if paused { "Paused" } else { "Recording" },
        (seconds / 60).min(99),
        seconds % 60
    )
}

// ── org.kde.StatusNotifierItem ───────────────────────────────────────────

struct Item {
    state: Arc<Mutex<(u64, bool)>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &'static str {
        "cosmic-recorder"
    }

    #[zbus(property)]
    fn title(&self) -> &'static str {
        "Cosmic Recorder — recording"
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let (_, paused) = *self.state.lock().expect("tray state poisoned");
        vec![render_pixmap(paused)]
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &'static str {
        ""
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> zbus::zvariant::OwnedObjectPath {
        zbus::zvariant::OwnedObjectPath::try_from("/Menu").expect("valid path")
    }

    /// A plain click stops the recording; the menu offers pause too.
    fn activate(&self, _x: i32, _y: i32) {
        signal_self(libc::SIGUSR1);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        signal_self(libc::SIGUSR2);
    }

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

// ── com.canonical.dbusmenu: live timer · Pause/Resume · Stop ─────────────

const ID_TIMER: i32 = 3;
const ID_PAUSE: i32 = 1;
const ID_STOP: i32 = 2;

struct Menu {
    state: Arc<Mutex<(u64, bool)>>,
    paused: Arc<AtomicBool>,
    revision: Arc<AtomicU32>,
}

/// dbusmenu's loosely-typed property bag (`a{sv}`).
type Props = HashMap<String, OwnedValue>;
/// One menu item as dbusmenu describes it: `(ia{sv}av)` — id, properties,
/// children. The shape is fixed by the protocol, not chosen by us.
type MenuItem = (i32, Props, Vec<OwnedValue>);
/// A `GetLayout` reply: `(u(ia{sv}av))` — revision, then the root item.
type Layout = (u32, MenuItem);

fn item_props(label: &str) -> Props {
    let mut props = HashMap::new();
    props.insert(
        String::from("label"),
        OwnedValue::try_from(Value::from(label.to_string())).expect("string value"),
    );
    props
}

/// The timer row: informational, not clickable.
fn timer_props(label: &str) -> Props {
    let mut props = item_props(label);
    props.insert(
        String::from("enabled"),
        OwnedValue::try_from(Value::from(false)).expect("bool value"),
    );
    props
}

fn menu_child(id: i32, label: &str) -> OwnedValue {
    let structure = Structure::from((id, item_props(label), Vec::<OwnedValue>::new()));
    OwnedValue::try_from(Value::from(structure)).expect("menu item value")
}

impl Menu {
    fn pause_label(&self) -> &'static str {
        if self.paused.load(Ordering::Relaxed) {
            "Resume recording"
        } else {
            "Pause recording"
        }
    }

    fn timer_text(&self) -> String {
        let (seconds, paused) = *self.state.lock().expect("tray state poisoned");
        timer_label(seconds, paused)
    }
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &'static str {
        "normal"
    }

    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_layout(
        &self,
        _parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> Layout {
        let mut root_props = HashMap::new();
        root_props.insert(
            String::from("children-display"),
            OwnedValue::try_from(Value::from(String::from("submenu"))).expect("string value"),
        );
        let timer_structure = Structure::from((
            ID_TIMER,
            timer_props(&self.timer_text()),
            Vec::<OwnedValue>::new(),
        ));
        let children = vec![
            OwnedValue::try_from(Value::from(timer_structure)).expect("menu item value"),
            menu_child(ID_PAUSE, self.pause_label()),
            menu_child(ID_STOP, "Stop recording"),
        ];
        (
            self.revision.load(Ordering::Relaxed),
            (0, root_props, children),
        )
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, Props)> {
        ids.into_iter()
            .filter_map(|id| match id {
                ID_TIMER => Some((id, timer_props(&self.timer_text()))),
                ID_PAUSE => Some((id, item_props(self.pause_label()))),
                ID_STOP => Some((id, item_props("Stop recording"))),
                _ => None,
            })
            .collect()
    }

    fn get_property(&self, _id: i32, _name: String) -> OwnedValue {
        OwnedValue::try_from(Value::from(String::new())).expect("string value")
    }

    fn event(&self, id: i32, event_id: String, _data: Value<'_>, _timestamp: u32) {
        if event_id == "clicked" {
            match id {
                ID_PAUSE => signal_self(libc::SIGUSR2),
                ID_STOP => signal_self(libc::SIGUSR1),
                _ => {}
            }
        }
    }

    fn event_group(&self, events: Vec<(i32, String, Value<'_>, u32)>) -> Vec<i32> {
        for (id, event_id, _data, _timestamp) in events {
            if event_id == "clicked" {
                match id {
                    ID_PAUSE => signal_self(libc::SIGUSR2),
                    ID_STOP => signal_self(libc::SIGUSR1),
                    _ => {}
                }
            }
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn items_properties_updated(
        emitter: &SignalEmitter<'_>,
        updated: Vec<(i32, Props)>,
        removed: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;
}

// ── lifecycle ────────────────────────────────────────────────────────────

/// Publish the indicator and keep its timer live from `updates`
/// (seconds, paused). Dropping the returned connection — and the update
/// sender — removes the item from the panel.
pub async fn start(
    mut updates: tokio::sync::watch::Receiver<(u64, bool)>,
) -> Result<zbus::Connection> {
    let state = Arc::new(Mutex::new(*updates.borrow()));
    let paused = Arc::new(AtomicBool::new(state.lock().expect("tray state").1));
    let revision = Arc::new(AtomicU32::new(1));

    let connection = zbus::Connection::session().await?;
    connection
        .object_server()
        .at("/StatusNotifierItem", Item {
            state: state.clone(),
        })
        .await?;
    connection
        .object_server()
        .at("/Menu", Menu {
            state: state.clone(),
            paused: paused.clone(),
            revision: revision.clone(),
        })
        .await?;

    let name = connection
        .unique_name()
        .ok_or_else(|| anyhow::anyhow!("no unique bus name"))?
        .to_string();
    let watcher = zbus::Proxy::new(
        &connection,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
    )
    .await?;
    watcher
        .call_method("RegisterStatusNotifierItem", &(name.as_str(),))
        .await?;

    // Live updates: redraw the icon each second, refresh the menu label on
    // pause changes. Ends when the recording (the sender) goes away.
    let task_connection = connection.clone();
    tokio::spawn(async move {
        let Ok(item_emitter) = SignalEmitter::new(&task_connection, "/StatusNotifierItem") else {
            return;
        };
        let Ok(menu_emitter) = SignalEmitter::new(&task_connection, "/Menu") else {
            return;
        };
        while updates.changed().await.is_ok() {
            let (seconds, now_paused) = *updates.borrow();
            let was_paused = {
                let mut state = state.lock().expect("tray state poisoned");
                let was = state.1;
                *state = (seconds, now_paused);
                was
            };
            // The menu's timer row ticks along with the recording.
            let _ = Menu::items_properties_updated(
                &menu_emitter,
                vec![(ID_TIMER, timer_props(&timer_label(seconds, now_paused)))],
                Vec::new(),
            )
            .await;
            if was_paused != now_paused {
                // The icon only changes shape on pause/resume.
                paused.store(now_paused, Ordering::Relaxed);
                let _ = Item::new_icon(&item_emitter).await;
                let new_revision = revision.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = Menu::layout_updated(&menu_emitter, new_revision, 0).await;
            }
        }
    });

    Ok(connection)
}
