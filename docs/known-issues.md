# Known issues

What is **still wrong** with cosmic-recorder, with cause and the correct fix.

Only open items live here. Bugs that have been fixed are recorded in
[../CHANGELOG.md](../CHANGELOG.md) — this file is not a history.

Two categories, and the difference matters:

- **Open defects** — known to be broken.
- **Unverified fixes** — changed and believed correct, but the original failure
  was never reproduced, so the fix is unproven.

---

## Open defects

### 1. Region recording across two displays is refused, not corrected

Region coordinates are relative to the top-left of the display the selection
overlay covered; stream pixels are relative to the top-left of the display the
portal granted. Those agree only when it is the **same** display — and the
portal lets the user choose, so it need not be.

`outputs::region_mismatch` now detects the case and the recording **fails with
a clear message** instead of silently cropping the wrong pixels. It uses the
overlay's size as the only identity available for the display the region was
drawn on: equal sizes are not proof of a match, but different ones are proof of
a mismatch. A single display can never mismatch and is short-circuited.

**Still not fixed:** two displays of the *same* size are indistinguishable this
way, and the correct answer — record the region the user actually drew — needs
real output identity carried from the overlay through to the crop. That means
knowing which output the layer surface landed on, which `iced_layershell` does
not report.

**Unverified:** the development machine has one display (`eDP-1` at 0,0), so
only the unit tests exercise the multi-display paths.

### 2. Surface morphing is a stack of timing workarounds

Five hard-coded `sleep`s (35/160/250/300/500 ms) and three fallback timers hide
the compositor presenting a stale buffer at new geometry during a resize. Seven
boolean fields on `App` encode the resulting state machine.

**Reported symptom:** the dock flashes when a panel is *closed*, and when it is
dragged by the grip. Closing is the worse of the two, and the cause is
structural — the single surface must shrink from the panel's height (600 design
px) back to the bar's (78), and the compositor shows the old buffer at the new
geometry while it does.

**Why a separate panel surface is the fix:** with the panel on its own surface,
the bar never resizes to make room. Opening creates a second surface above it;
closing destroys only that one. The bar stays continuously mapped, so there is
nothing to flash.

**API facts established (the non-obvious part):**

- Extra surfaces are **only** available in multi-window mode. In single-window
  `application` mode the `to_layer_message` macro generates just the geometry
  actions — `AnchorChange`, `SetInputRegion`, `AnchorSizeChange`, `LayerChange`,
  `MarginChange`, `SizeChange`, `ExclusiveZoneChange`,
  `KeyboardInteractivityChange`. There is **no** `NewPopUp`, `NewMenu` or
  `NewLayerShell`. So a popup-based shortcut does not exist.
- Multi-window mode is `#[to_layer_message(multi)]`, and every geometry action
  gains a named `id` field: `Message::MarginChange { id, margin }`,
  `Message::AnchorSizeChange { id, anchor, size }`, and so on. Every existing
  call site changes.
- The entry point becomes `iced_layershell::build_pattern::daemon`, whose
  `view` is `Fn(&State, window::Id) -> Element` — per surface, so `view` must
  dispatch on which surface it is drawing.
- `boot()` returns `(State, Task<Message>)`, so the first surface is opened by
  returning a `NewLayerShell` task; with `StartMode::Background` no surface
  exists until then.
- Surfaces are created with `Message::NewLayerShell { settings, id }` using
  `NewLayerShellSettings` (size, layer, anchor, exclusive_zone, margin,
  keyboard_interactivity, output_option, events_transparent, namespace) and
  destroyed with `Message::RemoveWindow(id)`.

**Scope:** the bar can keep morphing exactly as it does now, targeted at its own
id — only panels need to move to a second surface. That is far smaller than
converting every mode, and it addresses the reported symptom.

**Not attempted.** Whether it actually looks better is a visual property that
cannot be checked without a person watching: creating and destroying surfaces
trades a stale buffer for a brief map/unmap gap, which may or may not read as an
improvement. A previous surface-input change was shipped on exactly that kind of
unverifiable assumption and had to be reverted.

### 3. The capture stream intermittently delivers no frames

Observed during testing: the compositor grants the session, `pipewiresrc`
connects without error, and no frame ever arrives. The video branch never
negotiates caps and nothing is recorded.

**Root cause unknown.** It appeared only after a previous run was `SIGKILL`ed,
so the leading theory is that an uncleanly-terminated session leaves the
compositor in a state where the next stream is dead on arrival. It could not be
reproduced deliberately — three consecutive clean runs of the same scenario all
passed.

**Detected, not cured.** A frame counter fails the recording with an actionable
message if no frame arrives within `NO_FRAME_TIMEOUT`, and the output is
rejected if it is smaller than `MIN_USABLE_OUTPUT`. Before that, this silently
produced a zero-byte file reported as "Saved".

### 4. Long dropdowns would be clipped by the settings surface (latent)

A layer surface cannot draw outside its own bounds, and a `pick_list` menu is
drawn in an overlay layer *inside* the same surface.

**Measured, not assumed:** the settings surface is 600 design px, the panel
content is ~320, and a menu row is ~21 — so a dropdown has roughly 280 px of
headroom. The largest list here (desktop audio, 5 entries) needs ~110. Clipping
would need about **25 audio devices**, so this does not bite in practice.

Left open because the headroom is a coincidence of the current layout rather
than anything enforced. **Fix:** `LayerShellCustomAction::NewMenu`, which makes
the menu a real `xdg_popup` the compositor keeps on screen — but note the
`SetInputRegion` lesson below before reaching for surface actions.

### 5. The region border is a separate process

An attempt to fold it into the main surface with
`LayerShellCustomAction::SetInputRegion` was **reverted after it broke
click-through in real use**. What the attempt got wrong is worth recording:

- The runtime keeps **one shared `wl_region`** and, on each `SetInputRegion`,
  clears it with `region.subtract(0, 0, w, h)` where `w`/`h` come from
  `layer_shell_window.get_size()` — *the size the surface has right now*.
- A resize is asynchronous. Sending `SetInputRegion` in the same batch as
  `AnchorSizeChange` therefore clears against the **old, smaller** geometry, so
  anything previously added outside that rectangle survives.
- The reverted code also added a full-screen region in `morph_fullscreen()`
  immediately before adding the pill rectangle, and that full-screen add was
  never fully cleared — leaving the whole surface taking input.

So a future attempt must send `SetInputRegion` **from the `Resized` handler**,
once the surface actually has its final size, and must never add a region it
intends to replace in the same batch. Click-through cannot be verified without
a real region recording, so it needs a human in the loop.

The click-through border drawn during a region recording is a child process
(`--overlay X,Y,WxH`), because `events_transparent` is creation-time only in
`LayerShellSettings` and the main surface needs input.

It now exits on its own if the parent dies, so an orphan no longer draws an
undismissable rectangle forever. But the subprocess is unnecessary:
`LayerShellCustomAction::SetInputRegion` sets the input region at runtime, and
the `daemon` pattern allows a second surface with its own `events_transparent`.
Both exist in `iced_layershell` 0.19.

**Fix:** fold the overlay into the main process, with issue 2.

---

## Unverified fixes

Changed and believed correct, but the original failure was never reproduced —
treat as suspect until exercised in normal use.

| What | Why it is unverified |
|---|---|
| **The dock appearing in the video after a force-stop** (the original bug report) | Force-stop needs a genuinely stuck pipeline — stop pressed twice more than 3 s apart while the pipeline refuses to finalise. Every stop under test succeeded normally, so the path never ran. |
| The panel applet | Rebuilt and confirmed to start without crashing, but never run embedded in a real COSMIC panel. |

Confirmed in use since: region selection and cropping from the GUI, device
selection from the settings dropdowns, the four-edge region border, and the
device refresh on opening settings.

---

## Not defects, but worth knowing

- **Recording starts a second or two after launch.** GStreamer registry
  initialisation plus portal negotiation happen before the first frame, so a
  process that lives 20 s records about 17 s. Measured from the moment capture
  actually begins, duration tracks wall time to within 0.2 s.
- **Two full copies of iced are compiled.** `libcosmic` vendors its own, so the
  applet and the main binary cannot share widget code and the workspace builds
  iced, wgpu and cosmic-text twice. This is the cost of shipping a real COSMIC
  applet; it is why the applet is kept deliberately tiny.
