//! Output geometry, asked of the compositor directly.
//!
//! The dock's initial anchor is computed before any surface exists, so this
//! cannot come from a configure event. Replaces parsing `cosmic-randr list`:
//! one connection, two roundtrips, and it works on any wlroots compositor.

use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

/// A wrong guess only mis-scales the UI; it can never block the screen.
const FALLBACK: (u32, u32) = (1920, 1080);

/// One display, in the compositor's global logical coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Output {
    pub position: (i32, i32),
    pub size: (u32, u32),
}

#[derive(Default)]
struct Outputs {
    manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pending: Vec<wl_output::WlOutput>,
    /// Filled in across two events per output, so position and size arrive
    /// separately and are matched up by index.
    positions: Vec<(i32, i32)>,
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
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => state.positions.push((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                state.sizes.push((width as u32, height as u32))
            }
            _ => {}
        }
    }
}

delegate_noop!(Outputs: ignore wl_output::WlOutput);
delegate_noop!(Outputs: zxdg_output_manager_v1::ZxdgOutputManagerV1);

/// Every display the compositor advertises. Empty if there is no Wayland
/// display to ask.
pub fn all() -> Vec<Output> {
    query().unwrap_or_default()
}

/// The *smallest* advertised output: we cannot know which one the surface will
/// land on, and oversizing pushes controls off the edge — undersizing does not.
pub fn logical_size() -> (u32, u32) {
    all()
        .iter()
        .map(|output| output.size)
        .min_by_key(|(width, height)| u64::from(*width) * u64::from(*height))
        .unwrap_or(FALLBACK)
}

fn query() -> Option<Vec<Output>> {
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
    // Second roundtrip: collect what those objects report.
    queue.roundtrip(&mut state).ok()?;

    Some(
        state
            .positions
            .iter()
            .zip(&state.sizes)
            .map(|(&position, &size)| Output { position, size })
            .collect(),
    )
}

/// Whether a region drawn on an overlay of `reference` size can be trusted
/// against a stream granted at `stream_position`.
///
/// Region coordinates are relative to the top-left of the output the overlay
/// covered; stream pixels are relative to the top-left of the output the portal
/// granted. Those agree only when it is the *same* output — and the portal lets
/// the user pick, so it need not be.
///
/// Returns the reason it cannot be trusted, or `None` when it can.
pub fn region_mismatch(
    outputs: &[Output],
    reference: Option<(u32, u32)>,
    stream_position: (i32, i32),
) -> Option<String> {
    // One display: the overlay and the stream are necessarily the same output.
    if outputs.len() < 2 {
        return None;
    }
    let granted = outputs
        .iter()
        .find(|output| output.position == stream_position);
    let Some(granted) = granted else {
        return Some(format!(
            "the recorded display is at {stream_position:?}, which does not match any known \
             display — a region selection cannot be mapped onto it reliably"
        ));
    };
    // The overlay's size is the only identity we have for the display the
    // region was drawn on. Equal sizes are not proof, but different ones are
    // proof of a mismatch.
    match reference {
        Some(reference) if reference != granted.size => Some(format!(
            "the region was drawn on a {}×{} display but the recording is of a {}×{} one",
            reference.0, reference.1, granted.size.0, granted.size.1
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outputs() -> Vec<Output> {
        vec![
            Output {
                position: (0, 0),
                size: (1920, 1080),
            },
            Output {
                position: (1920, 0),
                size: (2560, 1440),
            },
        ]
    }

    #[test]
    fn a_single_display_can_never_mismatch() {
        let one = &outputs()[..1];
        assert!(region_mismatch(one, Some((1920, 1080)), (0, 0)).is_none());
        // Even a nonsensical reference: with one output there is nothing to
        // confuse it with, and HiDPI scaling handles the size difference.
        assert!(region_mismatch(one, Some((3840, 2160)), (0, 0)).is_none());
    }

    #[test]
    fn same_display_is_fine() {
        assert!(region_mismatch(&outputs(), Some((1920, 1080)), (0, 0)).is_none());
        assert!(region_mismatch(&outputs(), Some((2560, 1440)), (1920, 0)).is_none());
    }

    #[test]
    fn different_display_is_reported() {
        // Region drawn on the 1920×1080 panel, recording granted for the 2560×1440 one.
        let reason = region_mismatch(&outputs(), Some((1920, 1080)), (1920, 0))
            .expect("a cross-display region must be reported");
        assert!(reason.contains("1920×1080"), "{reason}");
        assert!(reason.contains("2560×1440"), "{reason}");
    }

    #[test]
    fn an_unknown_granted_position_is_reported() {
        assert!(region_mismatch(&outputs(), Some((1920, 1080)), (999, 999)).is_some());
    }

    #[test]
    fn no_reference_means_nothing_to_check() {
        assert!(region_mismatch(&outputs(), None, (1920, 0)).is_none());
    }
}
