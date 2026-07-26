# iced 0.14

`iced = { version = "0.14", features = ["tokio"] }`

iced is an Elm-architecture GUI toolkit. The whole UI in `src/app.rs` and
`src/overlay.rs` is four functions and one struct:

```rust
struct App { … }                              // all mutable state
enum Message { … }                            // everything that can happen
fn update(app: &mut App, msg: Message) -> Task<Message>
fn view(app: &App) -> Element<'_, Message>
fn subscription(app: &App) -> Subscription<Message>
```

`view` is called to produce a fresh widget tree whenever the state may have
changed. It takes `&App` — **it cannot mutate anything**. Every change goes
through `update`. If you find yourself wanting to cache something in `view`,
that value belongs in `App`.

---

## 1. `Task` — the only way to do work

`update` is synchronous. Anything slow or asynchronous is returned as a `Task`,
which the runtime drives on the tokio executor and whose result comes back as
another `Message`.

Patterns used in this codebase:

```rust
Task::none()                                   // nothing to do
Task::done(Message::MarginChange(m))           // deliver a message next tick
Task::batch([a, b])                            // several at once
Task::perform(some_future, |out| Message::X(out))
```

`Task::perform` is how the recorder is driven:

```rust
Task::perform(async move {
    Message::Finished(generation,
        recorder::record(config, started_tx, stop_rx, control_rx)
            .await.map_err(|e| e.to_string()))
}, |m| m)
```

The recording future outlives many `update` calls. Two consequences the code
already handles and that any change must keep handling:

- **The result can arrive after the state moved on.** Hence the `generation`
  counter: every recording gets a number, and `Message::Finished` is ignored
  unless it matches the *current* recording. Without it, a force-stopped
  recording finishing late would clobber a newer one.
- **Cancellation is cooperative.** There is no `task.abort()`. Stopping is
  done by signalling *into* the future over a channel (`oneshot` for stop,
  `mpsc` for pause/mute/abort), which is why `recorder::record` takes those
  channels as parameters rather than exposing a handle.

`Task::perform(tokio::time::sleep(d), |_| Message::X)` is used as a plain
timer. There are several of these (35 ms, 160 ms, 250 ms, 300 ms, 500 ms) and
they are all workarounds for compositor timing — see
[iced-layershell.md](iced-layershell.md).

---

## 2. `Subscription` — recurring sources of messages

Where `Task` is a one-shot, `Subscription` is a stream that the runtime keeps
alive as long as `subscription()` keeps returning it. Returning a different set
starts and stops subscriptions accordingly — so the subscription function
doubles as a declarative "what should be running right now".

```rust
event::listen().map(Message::IcedEvent)                     // raw input events
iced::time::every(Duration::from_millis(500)).map(|_| Tick) // the REC timer
Subscription::run(stop_signals)                             // Unix signals
```

`Subscription::run(f)` takes a function returning a `Stream` and identifies the
subscription **by the function's type**. Two `Subscription::run` calls with the
same function are the same subscription; that is why `stop_signals`,
`pause_signals` and `record_signals` are three separate named functions rather
than one function called with different arguments.

Note how the timer subscriptions are conditional:

```rust
if app.recording.as_ref().is_some_and(|r|
       r.started_at.is_some() && !r.paused() && r.final_seconds.is_none()) {
    subs.push(iced::time::every(500ms).map(|_| Message::Tick));
}
```

Stop ticking when paused, stop ticking once the final time is frozen. This is
the idiomatic use of the pattern: no timer to cancel, the condition *is* the
cancellation.

---

## 3. Events vs. widget messages

Two ways to learn about input:

- **Widget callbacks** — `button(...).on_press(Message::X)`,
  `mouse_area(...).on_press(...)`, `pick_list(options, selected, |v| …)`.
  Scoped to the widget, already hit-tested.
- **`event::listen()`** — every raw event for the surface, handled in
  `on_event`. Used here for things with no widget: region rubber-band
  selection, Escape handling, drag tracking, and surface `Resized`.

`Event::Window(window::Event::Resized(size))` is important beyond layout: on a
layer surface it is the compositor **confirming a geometry request**. The code
uses it as an acknowledgement signal (drag went fullscreen, panel appeared,
morph completed), which is legitimate but means a missed or coalesced resize
event leaves a state machine stuck — hence the fallback timers next to each
one.

---

## 4. Styling

iced 0.14 styling is closures, not stylesheets. Every widget takes a `style`
function from status to a style struct:

```rust
pub fn chip(s: f32, active: bool) -> impl Fn(&Theme, button::Status) -> button::Style
```

`src/theme.rs` is entirely this: functions returning closures, so the scale
factor and the active flag are captured. Statuses (`Hovered`, `Pressed`,
`Opened`) come from the widget.

Custom fonts are registered at startup and referenced by family name:

```rust
.font(theme::FONT_GEIST)                       // register the bytes
pub const BRAND: Font = font("Geist ExtraBold", Weight::Normal);
```

The family string must match the **name inside the TTF**, not the filename. All
four faces plus the Lucide icon font are `include_bytes!`-ed into the binary,
so there is no font dependency on the user's machine. Icons are text: a private
-use codepoint rendered in the Lucide font (`src/icons.rs`).

Window-level colour comes from `fn style(app, theme) -> iced::theme::Style`,
which sets `background_color`. The region-select dim uses this rather than a
widget background because the clear colour reliably covers the entire surface.

---

## 5. Renderer

iced 0.14 pulls in both `iced_wgpu` (GPU) and `iced_tiny_skia` (CPU) and picks
at runtime. In practice `wgpu` means the machine needs a working Vulkan or GL
driver; without one, iced falls back to software rendering rather than failing.
This matters for packaging — see [../packaging.md](../packaging.md).

---

## 6. Things worth knowing before changing the UI

- **`view` runs often.** It clones strings (`app.status.clone()`,
  `text(app.target_label())`). At this scale that is free; a per-frame
  animation at 60 fps rebuilding a large tree would not be.
- **Overlay widgets are clipped by the surface.** A `pick_list` dropdown is
  drawn in an overlay layer *inside the same surface*. On a normal window the
  window is large; on a layer surface sized to the panel, a long dropdown is
  cut off at the surface edge. Either size the surface for the worst-case menu
  or use the layer-shell popup actions.
- **`Element<'a, Message>` borrows from `App`.** Helper functions that build
  widgets from owned data return `Element<'static, Message>`; ones that borrow
  return `Element<'_, Message>`. Getting this wrong is the usual cause of
  lifetime errors when splitting `view` into helpers.
