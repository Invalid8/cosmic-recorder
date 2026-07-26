# ashpd 0.11 — xdg-desktop-portal

`ashpd = { version = "0.11", default-features = false, features = ["tokio"] }`

ashpd is a typed Rust wrapper over the **xdg-desktop-portal** D-Bus APIs. On
Wayland an ordinary application cannot read the screen — the compositor will
not let it. The portal is the sanctioned way to ask, and on COSMIC it is
served by `xdg-desktop-portal-cosmic`.

Two portals are used here:

| Portal | Where | For |
|---|---|---|
| `org.freedesktop.portal.ScreenCast` | `src/recorder.rs` | permission to capture, and the PipeWire stream |
| `org.freedesktop.portal.Notification` | `src/app.rs` (`notify_saved`) | the "Recording saved" toast |

`default-features = false` + `features = ["tokio"]` selects the tokio async
backend and drops the GTK/glib integration we do not want.

---

## 1. The ScreenCast handshake

The order is fixed by the specification. Every step is a round trip over the
session bus:

```rust
let proxy   = Screencast::new().await?;          // 1. connect to the portal
let session = proxy.create_session().await?;     // 2. open a session object
proxy.select_sources(&session,                   // 3. declare what we want
        CursorMode::Embedded,
        SourceType::Monitor.into(),
        false,                                   //    multiple = no
        restore_token.as_deref(),
        PersistMode::ExplicitlyRevoked).await?;
let response = proxy.start(&session, None)       // 4. THIS shows the dialog
                    .await?.response()?;
let fd = proxy.open_pipe_wire_remote(&session).await?;  // 5. get the fd
```

What each argument controls:

- **`CursorMode`** — `Hidden`, `Embedded` (drawn into the frames), or
  `Metadata` (delivered out-of-band so the app can composite it). We use
  `Embedded`, which is what a screen recorder wants. `Metadata` would allow a
  user setting for "record without the cursor" done client-side, but
  `Hidden` is the simpler way to offer that.
  `available_cursor_modes()` reports what the compositor supports.
- **`SourceType`** — a bitflag: `Monitor`, `Window`, `Virtual`. **We request
  `Monitor` only**, which is why the app cannot record a single window. Passing
  `SourceType::Monitor | SourceType::Window` would put a window tab in COSMIC's
  picker. `available_source_types()` reports support.
- **`multiple`** — `false`. `true` lets the user pick several outputs and
  returns several streams; we only ever read `streams().first()`.
- **`PersistMode::ExplicitlyRevoked`** — ask the portal to remember this grant
  until the user revokes it in system settings. This is what makes the
  permission dialog appear only once.

### `start()` is the one that blocks on a human

Steps 1–3 are silent. Step 4 is what makes COSMIC show the "Share your
screen?" dialog. If the user dismisses it, `.response()` yields
`Error::Response(Cancelled)`, which the app maps to a friendly message.

**This has a direct UX consequence.** The recorder starts a 3-2-1 countdown
first and only then calls `record()`, so on a first run the countdown finishes,
"recording" begins, and *then* the share dialog appears — and is captured in
the video. Negotiating the portal *before* the countdown fixes it: the dialog
is dismissed, the fd is in hand, and the countdown then covers only the
pipeline start.

---

## 2. Restore tokens

```rust
let response = proxy.start(&session, None).await?.response()?;
if let Some(token) = response.restore_token() {
    fs::write(token_path(), token)?;   // ~/.config/cosmic-recorder/restore-token
}
```

The portal returns a fresh token on each successful start. Feed it back into
the *next* `select_sources` call and the compositor re-grants silently.

Two things worth knowing:

- **The token rotates.** Each `start()` may return a new one; always write back
  what you get. The current code does.
- **Deleting the file resets the permission**, which is the documented recovery
  path when the grant goes stale (for example after the monitor layout
  changes). The compositor may also independently invalidate it, in which case
  the dialog simply reappears — harmless.

---

## 3. Session lifetime — the leak

`ashpd::desktop::Session` has **no `Drop` implementation**, and ashpd holds its
D-Bus connection in a process-wide `static SESSION: OnceLock<zbus::Connection>`
(`ashpd-0.11.1/src/proxy.rs:27`).

Both facts together mean:

> Letting a `Session` value go out of scope does **not** close the portal
> session. The session object stays alive on the bus, and the compositor keeps
> the PipeWire stream running, until the *process* exits.

The current `open_portal_stream()` creates the proxy and session as locals and
returns only `(node_id, size, fd)` — so both are dropped immediately, and every
recording leaves a live screencast session behind for the rest of the process's
life.

The fix is to keep the `Screencast` proxy and `Session` alive for the duration
of the recording and call `session.close().await` when it ends. `Session::close`
is provided precisely for this.

---

## 4. What `Stream` tells us, and what we ignore

```rust
pub fn pipe_wire_node_id(&self) -> u32;
pub fn size(&self)     -> Option<(i32, i32)>;
pub fn position(&self) -> Option<(i32, i32)>;   // ← currently unused
pub fn source_type(&self) -> Option<SourceType>;
pub fn id(&self) -> Option<&str>;
pub fn mapping_id(&self) -> Option<&str>;
```

- `pipe_wire_node_id()` → `pipewiresrc path=`
- `size()` → the stream resolution, and the reference for scaling the region
  crop.
- **`position()` is the output's origin in the compositor's global coordinate
  space, and the code never reads it.** On a single-monitor setup it is
  `(0, 0)` and nothing breaks. With two monitors, the second output's origin is
  non-zero, so region coordinates taken from the overlay are offset by exactly
  that amount and the wrong part of the screen is cropped.
- `id()` / `mapping_id()` identify *which* output was granted. Comparing that
  against the output the region overlay was drawn on is the reliable way to
  detect the "you selected a region on a different monitor" case instead of
  silently recording the wrong pixels.

---

## 5. The PipeWire file descriptor

`open_pipe_wire_remote()` returns an `OwnedFd` — a real Unix fd, not a handle.
It is passed to GStreamer as an integer:

```rust
let launch = build_pipeline(&config, node_id, fd.as_raw_fd(), stream_size)?;
```

`as_raw_fd()` **borrows**. The `OwnedFd` must stay alive for as long as
`pipewiresrc` is using it; if it drops, the fd closes and the source dies. In
the current code `fd` is a local in `record()` that lives until the function
returns, which is correct — but it is correct by accident of scoping rather
than by anything that would stop a future refactor from breaking it. A comment
or an explicit `drop(fd)` at the end makes the requirement visible.

---

## 6. The Notification portal

```rust
let proxy = NotificationProxy::new().await?;
proxy.add_notification("recording-saved",
        Notification::new("Recording saved").body(name.as_deref())).await?;
```

Simple and best-effort — every failure is swallowed, which is right for a
toast. `Notification` also supports `priority`, `icon`, and `button` actions;
a "Show in folder" / "Open" button would be the obvious upgrade, and needs
`NotificationProxy::receive_action_invoked` to be awaited somewhere for the
button to do anything.

The `"recording-saved"` id is a *replacement key*: reusing it means a second
recording replaces the first toast rather than stacking. Using the filename as
the id would stack them instead.

---

## 7. ashpd 0.12 is also in the tree

`Cargo.lock` contains both `ashpd 0.11.1` (ours) and `ashpd 0.12.3` (pulled in
by `libcosmic` for the applet). They coexist fine — Cargo links both — but it
is ~1 MB of duplicate code in the workspace and worth collapsing when the
applet's `libcosmic` pin is next moved forward.
