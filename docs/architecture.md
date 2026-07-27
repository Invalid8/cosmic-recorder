# Architecture

## Binaries

| Binary | Crate | Role |
|---|---|---|
| `cosmic-recorder` | root | the dock UI, the recording engine and the CLI, all one executable, selected by argv |
| `cosmic-recorder-applet` | `applet/` | a COSMIC panel applet that shells out to the above |

The root binary has four entry modes, dispatched in `main()`:

```
cosmic-recorder                 → GUI (or signal an existing instance)
cosmic-recorder --record        → GUI + start recording (or toggle an existing instance)
cosmic-recorder --stop          → signal the running instance to stop
cosmic-recorder --cli [opts]    → headless, record until Ctrl+C
```

## Single-instance and signalling

There is no D-Bus service and no socket. Coordination is a pidfile plus Unix
signals.

```
$XDG_RUNTIME_DIR/cosmic-recorder.pid      ← written at GUI start, removed at exit
```

| Signal | Meaning | Sent by |
|---|---|---|
| `SIGUSR1` | stop the recording (or cancel the countdown) | `--stop`, a second plain launch, Super+Shift+S, the tray icon, the tray menu |
| `SIGUSR2` | toggle pause | the tray menu |
| `SIGHUP`  | toggle recording | `--record`, the panel applet |

Each is turned into an iced `Subscription` by `signal_messages()`, which wraps
a `tokio::signal::unix::Signal` in a `futures_util::stream::unfold`.

The virtue of this design is that "stop a recording you cannot see" works from
a keyboard shortcut, a terminal, the applet and the tray by exactly one code
path. The costs:

- signals are the only channel, so `running_instance()` verifies
  `/proc/<pid>/comm` before sending — the kernel recycles pids, and a stale
  pidfile would otherwise signal an unrelated process.
- signals carry no payload, so the tray resorts to signalling *itself* to get
  events into the UI thread — see [libraries/zbus-tray.md](libraries/zbus-tray.md) §4.
- there is a launch/launch race on the pidfile. Harmless in practice.

Super+Shift+S is registered by `shortcut::ensure()`, which edits **COSMIC's own
RON shortcut config**. It splits the map structurally, re-emits other entries
byte-identically, and refuses when it cannot be certain. `--remove-shortcut`
undoes it.

## Surfaces

The GUI is **one** `wlr-layer-shell` surface reshaped between five modes:

```
Mode::Dock          620 × 78   design px, anchored Bottom|Left, margin = dock position
Mode::Dock + picker 620 × 150
Mode::Settings      620 × 600
Mode::Compact       400 × 70   (1 × 1 when "Recorder in video" is Hidden)
Mode::Countdown     470 × 200  anchor: empty (centred)
Mode::RegionSelect  fullscreen
Mode::RegionReady   fullscreen
```

During a **region** recording the surface goes fullscreen and draws the border
itself, using `LayerShellCustomAction::SetInputRegion` to keep everything
except the pill click-through. Every other mode restores a full input region on
morph — leaving a stale one would make the dock click-dead.

Every mode change is a surface resize, and every surface resize risks the
compositor flashing the stale buffer at the new geometry. `morph_soft()` works
around it with a blank frame and a 35 ms delay. That mechanism, its five
hard-coded sleeps and its three fallback timers are the most fragile part of
the codebase.

## Coordinate spaces

Three, and conflating them is the root of most layout and crop bugs:

```
design px ──× screen_w/1280──▶ logical px ──× stream/reference──▶ stream px
(design.pen)                   (cursor, surface)                  (the video)
```

- **design → logical** is `App::scale`, clamped to `[1.0, 2.5]`, from
  `outputs::logical_size()` (`xdg_output`).
- **logical → stream** is `Region::scaled(reference, stream)`, applied in
  `build_pipeline` only when the two differ. `reference` is the region overlay's
  surface size (`overlay_size`), falling back to the detected screen size.
- **stream px → crop insets** is `Region::crop_values`, which clamps to the
  frame and rounds down to even numbers for H.264.

What is missing from this chain is the **output origin**. `Stream::position()`
is read and warned about but not corrected for, so on a multi-monitor desktop a
region can be cropped from the wrong output. See
[libraries/ashpd-portals.md](libraries/ashpd-portals.md) §4.

## One recording, end to end

```
 user presses record
   └─ request_recording()                  PORTAL DIALOG happens HERE
       └─ begin_countdown()                mode = Countdown, 3 … 2 … 1
       └─ start_recording()                mode = Compact, generation += 1
           ├─ Task::perform(record(…))     ── the async recording future
           │    ├─ gst::init()
           │    │  (the portal was already negotiated, before the countdown)
           │    ├─ build()                 ── element by element, no launch string
           │    ├─ set_state(Playing)
           │    ├─ started.send((path, stream_size))  ─▶ Message::Started
           │    └─ run_until_stopped()     ── select! over stop / control / bus
           └─ Task::perform(started_rx)
 …
 user presses stop  ─▶ request_stop()
   ├─ first press:  final_seconds frozen, stop.send(())
   │                 └─ send EOS, wait ≤6 s for the bus to confirm
   │                     └─ set_state(Null) ─▶ Message::Finished(Ok(path))
   ├─ press within 3 s: ignored (an impatient double-click must not destroy a file)
   └─ press after 3 s:  Control::Abort ─▶ pipeline torn down, partial file deleted
```

**`generation`** exists because a `Finished` from an abandoned recording can
arrive after a new one has started. Every result is checked against the current
generation before it is allowed to change any state.

## State that is easy to get wrong

`App` has eight boolean-ish fields describing the drag and morph state
machines: `dragging`, `drag_settling`, `drag_live`, `drag_moved`, `drag_armed`,
`panel_anim_pending`, `morph_blank`, plus `drag_grab`/`drag_origin`. They are
not independent — for example `dragging && !drag_live` means "the drag surface
has been requested but not confirmed, draw nothing".

That is seven booleans encoding roughly five legal states. If this area is
reworked, an explicit `enum DragState { Idle, Requested, Live { grab, moved,
armed }, Settling }` makes the illegal combinations unrepresentable and removes
most of the guards.

## Persistence

| Path | Content |
|---|---|
| `~/.config/cosmic-recorder/config.json` | all settings (`AppConfig`) |
| `~/.config/cosmic-recorder/restore-token` | the portal grant |
| `$XDG_RUNTIME_DIR/cosmic-recorder.pid` | the running GUI's pid |
| `~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom` | **someone else's file**, edited to add Super+Shift+S |
| `~/.config/cosmic/com.system76.CosmicTheme.{Dark,Light}/v*/accent` | read-only, for the accent colour |

The theme read deliberately scans for the **highest** `v*` directory: COSMIC
leaves older versioned directories in place with stale colours, and only the
newest is current.
