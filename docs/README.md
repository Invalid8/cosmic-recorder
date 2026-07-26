# cosmic-recorder — developer documentation

This folder explains **the libraries this project is built on**, how each one
is actually used *here* (not in the abstract), what each one lets us change,
and where the current code fights the library instead of using it.

It exists because a bug list on its own is not enough to fix anything. To
change behaviour safely you have to know which layer owns that behaviour —
whether "the dock flashes when it resizes" is our bug, iced's bug, the layer
shell protocol's rule, or the compositor's.

## Read in this order

| Doc | What it answers |
|---|---|
| [architecture.md](architecture.md) | What the processes are, what the surfaces are, how a recording flows end to end |
| [libraries/gstreamer.md](libraries/gstreamer.md) | The capture/encode pipeline: elements, why each one is there, what is tunable |
| [libraries/ashpd-portals.md](libraries/ashpd-portals.md) | How we get permission to capture the screen, and the session lifecycle |
| [libraries/iced.md](libraries/iced.md) | The UI runtime: state, messages, tasks, subscriptions, styling |
| [libraries/iced-layershell.md](libraries/iced-layershell.md) | How the floating dock actually gets on screen, and why resizing is hard |
| [libraries/zbus-tray.md](libraries/zbus-tray.md) | The panel recording indicator (StatusNotifierItem + dbusmenu) |
| [libraries/libcosmic-applet.md](libraries/libcosmic-applet.md) | The separate COSMIC panel applet binary |
| [libraries/support-crates.md](libraries/support-crates.md) | tokio, serde, dirs, chrono, anyhow, futures-util |
| [runtime-dependencies.md](runtime-dependencies.md) | **Self-containment**: what the app shells out to, what must exist on the user's machine, and what we removed |
| [known-issues.md](known-issues.md) | What is still broken, with cause and the correct fix (fixed bugs live in CHANGELOG.md) |
| [packaging.md](packaging.md) | Versioning scheme and how the `.deb` is built |

## Vocabulary used throughout

- **stream pixels** — the resolution the portal actually hands us
  (`Stream::size()`). On a HiDPI screen this is the *physical* size.
- **logical pixels** — what the compositor reports to the toolkit and what
  cursor coordinates are in. On a 2× display these are half the stream pixels.
- **design pixels** — the units in `design/design.pen`, drawn against a
  1280-wide desktop. The UI multiplies them by `screen_width / 1280`.
  Mixing these three up is the single most common source of layout and crop
  bugs in this codebase; every conversion point is called out in the docs.
- **surface** — one `wlr-layer-shell` window. The main app has historically
  used exactly one and reshaped it; see
  [libraries/iced-layershell.md](libraries/iced-layershell.md).
