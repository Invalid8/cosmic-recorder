//! The output's logical size, asked of the compositor directly.
//!
//! The dock's initial anchor is computed before any surface exists, so this
//! cannot come from a configure event. Replaces parsing `cosmic-randr list`:
//! one connection, two roundtrips, and it works on any wlroots compositor.

use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

/// A wrong guess only mis-scales the UI; it can never block the screen.
const FALLBACK: (u32, u32) = (1920, 1080);

#[derive(Default)]
struct Outputs {
    manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pending: Vec<wl_output::WlOutput>,
    /// Logical sizes, in the order the compositor advertised the outputs.
    sizes: Vec<(u32, u32)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Outputs {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_output" => {
                // Version 2 is enough: xdg_output carries everything we read.
                state
                    .pending
                    .push(registry.bind::<wl_output::WlOutput, _, _>(name, 2, queue, ()));
            }
            "zxdg_output_manager_v1" => {
                state.manager = Some(registry.bind(name, 2, queue, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for Outputs {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalSize { width, height } = event
            && width > 0
            && height > 0
        {
            state.sizes.push((width as u32, height as u32));
        }
    }
}

delegate_noop!(Outputs: ignore wl_output::WlOutput);
delegate_noop!(Outputs: zxdg_output_manager_v1::ZxdgOutputManagerV1);

/// The *smallest* advertised output: we cannot know which one the surface will
/// land on, and oversizing pushes controls off the edge — undersizing does not.
pub fn logical_size() -> (u32, u32) {
    query().unwrap_or(FALLBACK)
}

fn query() -> Option<(u32, u32)> {
    let connection = Connection::connect_to_env().ok()?;
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    let _registry = connection.display().get_registry(&handle, ());

    let mut state = Outputs::default();
    // First roundtrip: learn what globals exist and bind them.
    queue.roundtrip(&mut state).ok()?;

    let manager = state.manager.clone()?;
    for output in std::mem::take(&mut state.pending) {
        manager.get_xdg_output(&output, &handle, ());
    }
    // Second roundtrip: collect the logical sizes those objects report.
    queue.roundtrip(&mut state).ok()?;

    state
        .sizes
        .iter()
        .copied()
        .min_by_key(|(width, height)| u64::from(*width) * u64::from(*height))
}
