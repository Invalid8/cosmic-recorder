//! The output's logical size, asked of the compositor directly.
//!
//! The dock's initial anchor and margin have to be computed *before* any
//! surface exists, so the size cannot come from a surface configure event.
//! This used to shell out to `cosmic-randr list` and parse its human-readable,
//! ANSI-coloured output — which meant depending on a COSMIC-only binary being
//! installed, and on its output format not changing.
//!
//! `zxdg_output_v1::logical_size` is that number, from the compositor, in
//! exactly the coordinate space the layer surface will be positioned in. One
//! connection, two roundtrips, no subprocess, and it works on any
//! wlroots-style compositor.

use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

/// Fallback when there is no Wayland display or no output reports a size.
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

/// The logical size of the output the dock will appear on.
///
/// Returns the *smallest* advertised output rather than the first: the layer
/// surface lands on whichever output is active, we cannot know which that is
/// before it exists, and sizing the UI for a screen larger than the real one
/// would push controls off the edge. Undersizing merely makes it a little
/// small on the larger screen.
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
