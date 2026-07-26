# Support crates

The small dependencies. Each entry says what it is used for *here* and what is
worth knowing before changing it.

---

## tokio 1

```toml
tokio = { version = "1", features = ["rt-multi-thread", "macros", "signal", "sync", "time"] }
```

Deliberately not `features = ["full"]` — only what is used:

| Feature | Used for |
|---|---|
| `rt-multi-thread` | the runtime iced drives tasks on; also `Runtime::new()` in `src/cli.rs` |
| `macros` | `tokio::select!` in the recording loop |
| `signal` | `SignalKind::user_defined1/2`, `hangup`, `ctrl_c` |
| `sync` | `oneshot`, `mpsc`, `watch` |
| `time` | `sleep`, `timeout` |

### Which channel, and why

Three kinds are used, and each choice is load-bearing:

- **`oneshot`** — stop, and "started". A recording stops exactly once. The
  *drop* of the sender also counts as a stop, which is how a dropped `App`
  cleanly ends a recording without extra bookkeeping.
- **`mpsc::unbounded`** — the control channel (mute, pause, abort). Many
  messages, from `update`, which is synchronous and therefore cannot block —
  so it must be unbounded (or `try_send`). Unbounded is safe here because the
  producer is human-paced.
- **`watch`** — the tray timer. Only the latest value matters and a slow
  consumer must not build a backlog. Closing the sender ends the consumer's
  loop, which is how the tray task's lifetime is tied to the recording's.

### `select!` and cancel-safety

```rust
tokio::select! {
    _ = &mut stop => break,
    Some(command) = control.recv() => { … }
    msg = messages.next() => { … }
}
```

`select!` **drops** the futures that did not complete, so every branch must be
cancel-safe — safe to poll, abandon, and re-create. `oneshot::Receiver` (polled
through `&mut`), `mpsc::Receiver::recv` and `StreamExt::next` all are. A future
that consumes input before completing would lose it here.

Note also that a branch with a **pattern** (`Some(command) = …`) is *disabled*
when the pattern does not match, rather than looping. That is what makes a
closed control channel stop being selected instead of spinning.

---

## futures-util 0.3

```toml
futures-util = { version = "0.3", default-features = false }
```

`default-features = false` drops the `std`-heavy executor machinery; only the
`Stream` combinators are needed:

- `StreamExt::next()` on the GStreamer bus stream;
- `stream::unfold` in `signal_messages`, which turns a Unix signal handler into
  a `Stream<Item = Message>` for `Subscription::run`. `unfold` is the right
  tool for "carry a piece of state across iterations" — here, lazily creating
  the signal listener on first poll and keeping it thereafter.

---

## anyhow 1

Application-level error handling. `Result<T>` aliases `Result<T, anyhow::Error>`;
`.context("…")` adds a message; `bail!` early-returns.

Deliberately *not* `thiserror` — nothing here needs to match on error variants.
The one place it shows through is `friendly_error()` in `src/app.rs`, which
does string matching on the formatted error:

```rust
if lower.contains("cancelled") { … } else if lower.contains("aborted") { … }
```

That is the tell that a typed error would be better at the recorder boundary.
Two or three named variants (`Cancelled`, `Aborted`, `Other`) would remove the
string matching without giving up anyhow inside the recorder.

---

## serde 1 + serde_json 1

Persisted settings (`~/.config/cosmic-recorder/config.json`) and, historically,
parsing `pactl --format=json` output.

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig { … }
```

**`#[serde(default)]` on the struct is the important line.** It means a config
file written by an older version, missing fields added later, still loads —
missing fields take their `Default`. Without it, adding one field would make
every existing config fail to parse. `AppConfig::load` also falls back to
`Default` on any parse error, so a corrupted file costs settings, not a crash.

`Quality` and `SoundMix` derive `Serialize`/`Deserialize` as plain enums, so
they are stored as strings (`"Native"`, `"MicAndSystem"`) — readable and
stable as long as the variant names do not change. Renaming a variant is a
silent config-format break; `#[serde(rename = "…")]` pins the wire name if a
variant ever needs renaming.

---

## dirs 6

XDG base directories:

| Call | Used for |
|---|---|
| `config_dir()` | `~/.config/cosmic-recorder/{config.json, restore-token}`, and reading COSMIC's own theme and shortcut configs |
| `video_dir()` | default save folder |
| `picture_dir()`, `download_dir()`, `home_dir()` | the other save-folder options |

Every one of these returns `Option` and every one is unwrapped with a fallback
chain, which is right — on a minimal system `XDG_VIDEOS_DIR` may not exist.

The catch that bites elsewhere: **these paths are localised**. On a
non-English system `video_dir()` is `~/Vidéos`, `~/Видео`, and so on — and a
path containing a space is what breaks the GStreamer pipeline string. See
[gstreamer.md](gstreamer.md) §2.

---

## chrono 0.4

One use:

```rust
format!("recording-{}.mp4", chrono::Local::now().format("%Y-%m-%d_%H-%M-%S"))
```

`Local` (not `Utc`) so filenames match the user's wall clock. The format is
sortable and filesystem-safe.

This is the only reason chrono is a dependency. `std::time::SystemTime` plus
manual formatting would remove it, but chrono is small, and local-time
conversion by hand is not worth doing.

---

## Crates that are *not* dependencies but should be

The self-containment work adds these; see
[../runtime-dependencies.md](../runtime-dependencies.md):

- **`libc`** — `kill(2)` / `raise(2)` directly, instead of forking a `kill`
  process. Already in the tree transitively.
- **`wayland-client` + `wayland-protocols`** — read the output's logical size
  from `xdg_output` instead of parsing `cosmic-randr list`. Both already in the
  tree via `layershellev`.
