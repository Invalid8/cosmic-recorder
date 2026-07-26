# iced_layershell 0.19 (+ layershellev)

`iced_layershell = "0.19"`

This is what makes the dock a **dock** rather than a window: it swaps iced's
winit backend for one that speaks `zwlr_layer_shell_v1`, the Wayland protocol
for panels, docks, notifications and lock screens.

A layer surface, unlike a normal window:

- is placed by the **compositor**, from an anchor + margin, not by the app;
- lives on a **layer** (`Background` / `Bottom` / `Top` / `Overlay`) rather
  than in the window stack, so it is above every normal window;
- is present on **every workspace**;
- **cannot draw outside its own bounds** — no shadows escaping, no menus
  overflowing;
- can be **input-transparent**, but only if declared at creation time.

Understanding these five rules explains almost every awkward thing in
`src/app.rs`.

---

## 1. Setup

```rust
application(new, namespace, update, view)
    .style(style).subscription(subscription)
    .settings(Settings {
        layer_settings: LayerShellSettings {
            anchor: Anchor::Bottom | Anchor::Left,
            layer: Layer::Top,
            size: Some((w, h)),
            margin: (top, right, bottom, left),
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            ..Default::default()
        }, ..Default::default()
    })
    .font(…).run()
```

Field by field:

- **`anchor`** — which screen edges the surface sticks to. Anchoring to
  opposite edges (`Left | Right`) stretches it. Anchoring to
  `Top|Bottom|Left|Right` makes it fullscreen; `Anchor::empty()` centres it.
  The margin is then interpreted **relative to the anchored edges** — this is
  why `morph()` must change anchor and margin together and why the margin
  tuple means different things in the two branches.
- **`layer: Top`** — above normal windows, below `Overlay` (which is where
  lock screens and OSDs live). `Top` is right for a dock.
- **`size`** — `None` means "as large as the anchors imply"; used for the
  fullscreen region overlay.
- **`exclusive_zone`** — how much screen to reserve so other windows do not
  overlap. Defaults to `-1` ("do not reserve, and ignore other exclusive
  zones"), which is what a floating dock wants. Setting it to the dock height
  would make maximised windows shrink to make room, like the real panel.
- **`keyboard_interactivity`** — `None` (never focus), `OnDemand` (focus on
  click), `Exclusive` (grab everything). `OnDemand` is what lets Escape reach
  the region overlay. `Exclusive` would let the dock own hotkeys but would
  break every other window's input.
- **`events_transparent`** — click-through. **Creation-time only.** This one
  constraint is why the region border is a whole separate process
  (`src/overlay.rs`, launched as `--overlay X,Y,WxH`): the main surface needs
  input, the border must not take it, and one surface cannot be both.

---

## 2. Runtime reconfiguration: `#[to_layer_message]`

The macro adds variants to the app's `Message` enum:

```rust
#[to_layer_message]
#[derive(Debug, Clone)]
enum Message { RecordPressed, … }
```

Returning one of the added variants from `update` reconfigures the live
surface. The full set (`iced_layershell::actions::LayerShellCustomAction`):

| Variant | Effect |
|---|---|
| `AnchorChange(Anchor)` | re-anchor |
| `AnchorSizeChange(Anchor, (u32, u32))` | re-anchor and resize atomically |
| `SizeChange((u32, u32))` | resize |
| `MarginChange((i32,i32,i32,i32))` | move |
| `LayerChange(Layer)` | move between layers |
| `ExclusiveZoneChange(i32)` | reserve/release screen space |
| `KeyboardInteractivityChange(_)` | change focus behaviour |
| **`SetInputRegion(ActionCallback)`** | **set the click-through region at runtime** |
| `NewLayerShell { settings, id }` | **create an additional layer surface** |
| `NewPopUp` / `NewMenu { settings, id }` | xdg-positioner popups |
| `RemoveWindow`, `ForgetLastOutput` | teardown |

The last three rows matter for this project and are currently unused:

- `SetInputRegion` takes a `Fn(&WlRegion)` callback and sets the surface's
  input region on the fly. The "input transparency is creation-time only"
  limitation that forces the separate overlay process **is not actually
  binding in this version of the library.**
- `NewLayerShell` (with the `daemon` build pattern rather than `application`)
  creates additional surfaces, each with its own settings — including its own
  `events_transparent`. That is the other way to get the border overlay
  in-process.

The macro also requires `Message: TryInto<LayerShellCustomActionWithId>`, which
is why the catch-all `_ => Task::none()` arm exists in `update`: the generated
variants are handled by the runtime, not by us.

---

## 3. The resize problem, and why the code is full of `sleep(35ms)`

**Symptom:** every time the surface changes size, the dock visibly flashes or
appears momentarily at a screen corner.

**Cause:** resizing a layer surface is a round trip. The app requests a new
size; the compositor replies with a `configure`; the app draws at the new size
and commits. In between, the compositor has the *old buffer* and the *new
geometry*, and it presents that combination for at least one frame. The stale
buffer contains the dock, drawn at the old position — so the dock appears
somewhere wrong for a frame.

**The current workaround** (`morph_soft`) is a two-phase commit:

1. set `morph_blank = true`, so `view` returns an empty `Space` — a fully
   transparent frame;
2. `sleep(35 ms)` so that frame is definitely committed;
3. *then* send `AnchorSizeChange` + `MarginChange`;
4. clear the flag when `Resized` arrives, or on a 250 ms fallback timer.

The stale buffer the compositor flashes is now transparent, so nothing is
visible. Dragging does the same thing at both ends, plus a "settle" phase
because the drag surface is fullscreen and shrinking back is another resize.

This works, but it is worth being honest about what it is: **a timing
workaround for a protocol round trip**, with five hard-coded delays and three
fallback timers guarding against a `configure` that never arrives. It is the
most fragile part of the codebase, and it exists because the whole UI is
**one surface being reshaped into five different modes** (dock, settings,
compact pill, countdown card, fullscreen region overlay).

**The structural alternative** is the `daemon` build pattern with
`NewLayerShell`: one surface per mode, each created at its final geometry and
destroyed when the mode ends. Creating a surface has no stale buffer to flash,
because there is no previous buffer. That removes `morph_blank`, `drag_settling`,
`panel_anim_pending`, `MorphNow`, `MorphBlankClear`, `DragMorphNow`,
`DragSettleMorph`, `DragSettleDone`, `DragLiveCheck` and all five sleeps.

That is a large, invasive change with real risk, so it is recorded here as the
known correct direction rather than presented as a quick fix.

---

## 4. Dragging

Layer surfaces have no compositor-side move. The app implements it:

1. grip handle pressed → surface goes **fullscreen**;
2. while fullscreen, cursor coordinates are screen-global, so the bar is drawn
   *at the cursor* by pure re-rendering — no compositor round trips, so it is
   smooth;
3. on drop, the surface re-anchors to the new margin and shrinks back.

Two placement gestures are supported: hold-drag (drops on release) and
click-move-click (a clean click arms it, the next click places it — no button
held, so there is no compositor pointer grab to fight).

`drag_live` is the acknowledgement that the fullscreen resize actually landed;
until it is true the bar is not drawn, because its coordinates would be wrong.
`DragLiveCheck` after 500 ms aborts the drag if the compositor never confirmed
— without it, a missed `configure` would leave an invisible bar.

---

## 5. Screen size

The compositor does not tell the app the output size until a surface exists and
is configured. Bootstrapping is therefore awkward: the initial anchor/margin
must be computed *before* there is anything to measure.

The code currently shells out to `cosmic-randr list` and parses its output —
which works on COSMIC and nowhere else, adds an external binary dependency, and
parses ANSI colour codes out of human-readable text.

The library-level alternative is to bind `wl_output` and
`zxdg_output_manager_v1` directly (`wayland-client` and `wayland-protocols` are
already in the dependency tree via `layershellev`) and do one `roundtrip`.
`xdg_output.logical_size` is exactly the number needed, in exactly the right
coordinate space. See [../runtime-dependencies.md](../runtime-dependencies.md).

`StartMode` also matters here and is left at its default:

| `StartMode` | Meaning |
|---|---|
| `Active` (default) | the currently focused output |
| `AllScreens` | a surface on every output |
| `TargetScreen(String)` | a named output |
| `Background` | no surface until asked |

On a multi-monitor setup the dock appears on whichever output is active at
launch, and there is no user control over that. `TargetScreen` plus a setting
would be the fix.

---

## 6. Multi-monitor

This is the weakest area, and it is a design consequence rather than a bug in
any one place:

- the dock is on one output (`StartMode::Active`);
- the region overlay is on that same output, and its coordinates are local to
  it;
- the portal streams whichever output the **user picked in COSMIC's dialog**,
  which may be a different one;
- `Stream::position()` — the granted output's origin in global coordinates —
  is never read.

So on a two-monitor setup a region selection can be applied to the wrong
output's stream, silently cropping the wrong pixels. Fixing it properly means
carrying an output identity from selection through to crop, and comparing it
against `Stream::id()` / `mapping_id()`.
