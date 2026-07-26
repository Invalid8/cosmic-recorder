# zbus 5 — the panel recording indicator

`zbus = { version = "5", default-features = false, features = ["tokio"] }`

zbus is a pure-Rust D-Bus implementation. `src/tray.rs` uses it to **serve**
two interfaces, so the COSMIC panel's status-area applet can show a recording
indicator. This is the opposite direction from ashpd, which only *calls*
services.

`default-features = false` + `tokio` avoids pulling in the async-io runtime
alongside the tokio one already in use.

---

## 1. The protocol: StatusNotifierItem

There is no Wayland "system tray". The de-facto standard is KDE's
**StatusNotifierItem** (SNI), which COSMIC's status-area applet speaks. The
handshake:

1. the app exports `org.kde.StatusNotifierItem` at some object path;
2. the app exports `com.canonical.dbusmenu` for the context menu;
3. the app calls `RegisterStatusNotifierItem` on
   `org.kde.StatusNotifierWatcher`, passing its own **unique bus name**;
4. the panel connects back and reads the item's properties.

```rust
let connection = zbus::Connection::session().await?;
connection.object_server().at("/StatusNotifierItem", Item { … }).await?;
connection.object_server().at("/Menu", Menu { … }).await?;
let name = connection.unique_name()…;
watcher.call_method("RegisterStatusNotifierItem", &(name.as_str(),)).await?;
```

**The connection is the lifetime.** Drop it and the bus name disappears, the
watcher notices, and the icon is removed. That is why `App` stores
`tray: Option<zbus::Connection>` and `end_recording_ui` sets it to `None` —
setting a field to `None` is the entire teardown.

Registration is best-effort: if no watcher exists (no status-area applet on the
panel), the call fails, the task returns `Err`, and the app carries on without
an indicator. Correct behaviour — the indicator is a nicety.

---

## 2. Serving an interface

```rust
#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)] fn category(&self) -> &'static str { "ApplicationStatus" }
    #[zbus(property)] fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> { … }
    fn activate(&self, _x: i32, _y: i32) { … }          // a method
    #[zbus(signal)] async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}
```

The macro derives the introspection XML and the dispatch from the impl block.
Rust types are mapped to D-Bus signatures automatically:
`Vec<(i32, i32, Vec<u8>)>` becomes `a(iiay)`, which is exactly the SNI pixmap
type.

`#[zbus(signal)]` declares a signal as a function with no body; calling it
emits. Because these are async and need an emitter, they are called as
associated functions:

```rust
Item::new_icon(&item_emitter).await
```

### The icon

`icon_name` returns `""`, so the panel falls back to `icon_pixmap`: raw
**ARGB32 in network byte order**, 24×24, generated pixel by pixel
(`render_pixmap`) — a red dot while recording, amber pause bars while paused.

Drawing it by hand avoids needing an icon theme installed, and lets the icon
reflect state. The trade-off is that it does not follow the panel's theme or
scale to a HiDPI panel. Shipping two symbolic SVGs and setting `icon_name`
would theme correctly; keeping the pixmap keeps it self-contained. The current
choice is the self-contained one, deliberately.

Note the comment in the source: the panel renders **square** icons, so a wide
"dot + 00:42" pixmap gets squeezed. That is why the live timer lives in the
menu instead of the icon.

---

## 3. The menu: com.canonical.dbusmenu

dbusmenu is a remote menu protocol: the panel asks for a layout, renders it
natively, and reports clicks back.

```rust
fn get_layout(…) -> (u32, (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>))
//               revision   id  properties                  children
```

Items are `(id, properties, children)` structures nested arbitrarily deep.
Properties are a loosely-typed string→variant map; the ones used here are
`label`, `enabled` (the timer row is informational, so `enabled: false`), and
`children-display: "submenu"` on the root.

Two update mechanisms, and using the right one matters:

- **`ItemsPropertiesUpdated`** — "these items' properties changed". Cheap. Used
  every second for the ticking timer label.
- **`LayoutUpdated(revision, parent)`** — "the structure changed, re-fetch".
  Expensive. Used only when the Pause/Resume label flips.

Sending `LayoutUpdated` every second would make the panel re-fetch the whole
menu once a second. The split is deliberate.

`revision` must increase monotonically or hosts ignore the update — hence
`AtomicU32` and `fetch_add`.

---

## 4. Getting events back into the UI

The D-Bus handlers run on zbus's executor. The iced `update` loop runs
elsewhere. Currently they communicate by **the process signalling itself**:

```rust
fn signal_self(signal: &str) {
    let _ = std::process::Command::new("kill")
        .args([signal, &std::process::id().to_string()])
        .spawn();
}
```

…which the app receives through its `SIGUSR1`/`SIGUSR2` subscriptions.

This works, and it has the pleasing property that the tray uses exactly the
same path as `cosmic-recorder --stop`. But as written it has two real problems:

- it **forks a process to send a signal to itself**, and depends on a `kill`
  binary being in `PATH`;
- `.spawn()` is never `.wait()`ed, so **every menu click leaks a zombie
  process** for the lifetime of the recording.

The minimal fix is `libc::raise(SIGUSR1)`. The better fix is to hand the tray
an `mpsc::UnboundedSender<Message>` and have the app consume the receiver as a
subscription — no signals, no processes, no zombies, and the message can carry
data.

---

## 5. Shared state

```rust
state: Arc<Mutex<(u64, bool)>>      // (seconds, paused) — read by D-Bus handlers
paused: Arc<AtomicBool>             // read on the hot path for the label
revision: Arc<AtomicU32>            // monotonic menu revision
```

The interface methods are **synchronous** `fn`s called from zbus's executor, so
they cannot `await`. A `std::sync::Mutex` is correct here precisely because it
is never held across an await point.

The bridge from the app is a `tokio::sync::watch` channel:

```rust
while updates.changed().await.is_ok() { … }
```

`watch` is the right primitive — the tray only ever wants the *latest* value,
and a slow panel must not build a backlog. When the recording ends, the
`Recording` struct holding the `Sender` is dropped, `changed()` returns `Err`,
and the loop exits. The task's lifetime is tied to the recording's by
construction rather than by a cancellation flag.
