# libcosmic — the COSMIC panel applet

```toml
libcosmic = { git = "https://github.com/pop-os/libcosmic",
              default-features = false,
              features = ["applet", "tokio", "wayland"] }
```

`applet/` is a **second binary**, `cosmic-recorder-applet`. It exists because
COSMIC panel applets are not generic tray icons: they are separate processes
that the panel launches and embeds, and they must be built on libcosmic to get
the panel's positioning, theming and popup handling.

This is why the project has both an applet *and* the StatusNotifierItem in
`src/tray.rs`. They are different things:

| | `src/tray.rs` (SNI) | `applet/` (libcosmic) |
|---|---|---|
| Lives in | the main process | its own process |
| Shown | only while recording | always, once pinned |
| Added by | nothing — it just appears | Settings → Panel → Configure applets |
| Purpose | recording status + stop/pause | launch / toggle recording |

---

## 1. libcosmic vs. iced

libcosmic is a fork of iced plus COSMIC's design system. The architecture is
recognisably the same, with a trait instead of free functions:

```rust
impl cosmic::Application for Applet {
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = "io.github.cosmic_recorder.Applet";

    fn core(&self) -> &Core;                      // required boilerplate
    fn update(&mut self, message: Message) -> Task<Message>;
    fn view(&self) -> Element<'_, Message>;
}
fn main() -> cosmic::iced::Result { cosmic::applet::run::<Applet>(()) }
```

`Core` is libcosmic's shared state — theme, scaling, window ids, and
`core.applet`, which carries everything the panel told this applet about
itself (size, anchor, which panel it is on).

**`APP_ID` must match the `.desktop` file's basename**, or the panel cannot
associate the applet with its entry.

Because libcosmic vendors its own `iced`, the applet and the main binary have
**separate, incompatible** iced dependency trees. They cannot share widget
code, and the workspace compiles two full copies of iced, wgpu and cosmic-text.
That is the main cost of having an applet at all, and it is why the applet is
kept deliberately tiny.

---

## 2. The applet button and popup

```rust
self.core.applet.icon_button("media-record-symbolic")
    .on_press_with_rectangle(move |offset, bounds| { … })
```

`applet::icon_button` sizes and themes the button to the panel automatically —
this is the main reason to use libcosmic rather than rolling a layer surface.
`on_press_with_rectangle` hands back the button's on-screen rectangle, which is
needed to anchor the popup under it.

Popups go through libcosmic's surface actions:

```rust
Message::Surface(app_popup::<Applet>(
    |_| Default::default(),
    move |state: &mut Applet| { /* build popup settings, store the Id */ },
    Some(Box::new(|state: &Applet| { /* render the popup contents */ })),
))
```

Three closures: initial state, a mutating setup step that allocates an
`Id::unique()` and builds `get_popup_settings(...)`, and a view. The popup is a
real `xdg_popup` positioned by the compositor, so it is constrained to the
screen automatically.

`on_close_requested` must map to a message that clears the stored `Id` —
otherwise the applet believes a destroyed popup is still open and the button
stops working.

`core.applet.popup_container(...)` applies the standard COSMIC popup styling
(background, radius, padding), and `cosmic::applet::menu_button` gives rows
that look like every other applet's menu.

---

## 3. How the applet talks to the recorder

It does not link the recorder. It runs it:

```rust
let args: &[&str] = match self {
    Action::ToggleRecord => &["--record"],
    Action::Stop         => &["--stop"],
    Action::Open         => &[],
};
std::process::Command::new("cosmic-recorder").args(args).spawn();
```

The main binary's single-instance logic turns those into signals to the
already-running process (`SIGHUP` to toggle, `SIGUSR1` to stop) — see
[../architecture.md](../architecture.md).

Two weaknesses in this as written:

- **`"cosmic-recorder"` is resolved through `PATH`.** If the pair is installed
  to `~/.local/bin` and the panel's environment does not include it, every
  button silently does nothing. Resolving relative to
  `std::env::current_exe()` first, with `PATH` as a fallback, makes the two
  binaries find each other wherever they are installed.
- `.spawn()` is not reaped, leaving a zombie per click. `Command::spawn`
  followed by dropping the `Child` does not wait. The child is short-lived, so
  this is minor, but it is the same mistake as in `src/tray.rs`.

---

## 4. The dependency itself

The git dependency has **no `rev`**, so `Cargo.toml` says "whatever
`pop-os/libcosmic` HEAD is". `Cargo.lock` pins it (currently
`0eef591171c6c449b99fe0966571cd3ea3507919`), which keeps ordinary builds
reproducible — but any `cargo update` silently moves to a new upstream commit
of a fast-moving, pre-1.0 library.

For a project that is going to be packaged and released, pin it explicitly:

```toml
libcosmic = { git = "…", rev = "0eef591171c6c449b99fe0966571cd3ea3507919", … }
```

A git dependency also means **`cargo build` needs network access and `git`**,
which is a problem for reproducible or offline package builds. `cargo vendor`
solves that when the time comes.

The applet crate is also on `edition = "2021"` while the root crate is on
`edition = "2024"` — harmless, but there is no reason for them to differ.
