# Self-containment: what this app needs from the user's machine

The goal: **everything the app uses should come from a library it links, not
from a program it hopes is installed.** Anything that cannot — because it is a
system service or a codec plugin — must be a declared package dependency, not
an unchecked assumption.

This document is the audit. Status column: ✅ fixed, ⚠️ unavoidable but
declared, ❌ outstanding.

---

## 1. External programs the code executes

| Program | Where | From | Status |
|---|---|---|---|
| `pactl` | `src/recorder.rs` — device lists, default source/sink | `pulseaudio-utils` | ✅ replaced by `gst::DeviceMonitor` |
| `cosmic-randr` | `src/app.rs` — screen size | `cosmic-randr` (COSMIC-only) | ✅ replaced by a `wl_output`/`xdg_output` query |
| `kill` | `src/main.rs`, `src/tray.rs` — signalling | `procps` | ✅ replaced by `libc::kill` / `libc::raise` |
| `cosmic-recorder` | `applet/src/main.rs` | this package | ⚠️ intentional; now resolved next to the applet's own executable before falling back to `PATH` |
| itself, `--overlay` | `src/app.rs` | this package | ⚠️ intentional; resolved via `current_exe()` |

### Why `pactl` could go

GStreamer's own `DeviceMonitor` returns everything the `pactl` parsing produced,
from a library already linked. Verified on the development machine:

```
class=Audio/Source  default=true
  display    = "Cannon Point-LP High Definition Audio Controller Digital Microphone"
  node.name  = "alsa_input.pci-0000_00_1f.3-platform-skl_hda_dsp_generic.HiFi__Mic1__source"
```

- `node.name` is **byte-identical** to the string `pulsesrc device=` expects.
- `display_name()` is the same description COSMIC's sound settings shows —
  which was the whole reason for preferring `pactl --format=json` over
  `pactl list short`.
- the `is-default` property replaces `pactl get-default-source` and
  `pactl get-default-sink`.

This also removes the JSON-parsing path, the `pactl list short` fallback path,
and the label-shortening heuristics that existed to cope with `pactl`'s output
formats — roughly 90 lines for about 30.

### Why `cosmic-randr` could go

It was used for one number: the output's logical size, needed before any
surface exists. `wayland-client` and `wayland-protocols` are already in the
dependency tree (via `layershellev`), and `zxdg_output_v1.logical_size` is
exactly that number, in exactly the right coordinate space, from the
compositor itself.

The replacement is one connection, one `roundtrip`, no subprocess, no ANSI
stripping, and it works on **any** wlroots-style compositor rather than COSMIC
only.

### Why the `kill` binary could go

`std::process::Command::new("kill")` forks a process to deliver a signal —
including, in `src/tray.rs`, to *itself*. `libc::kill(pid, SIGUSR1)` and
`libc::raise(SIGUSR1)` are single syscalls. This also fixes the zombie-process
leak in `tray.rs`, where the spawned `kill` was never reaped.

---

## 2. Files belonging to other software

| Path | Access | Notes |
|---|---|---|
| `~/.config/cosmic/com.system76.CosmicTheme.*/v*/accent` | read | Absent on non-COSMIC systems; falls back to the built-in accent. Fine. |
| `~/.config/cosmic/com.system76.CosmicTheme.Mode/v1/is_dark` | read | Same. |
| `~/.config/cosmic/…Shortcuts/v1/custom` | **write** | Adds/removes the Super+Shift+S entry. Parsed structurally and re-emitted byte-identically; refuses anything it cannot split with certainty. `--remove-shortcut` undoes it. |

---

## 3. Things that genuinely must be on the system

These cannot be vendored — they are system services and out-of-process codecs.
They belong in the package's `Depends`.

Each row below was established with `dpkg -S` against the `.so` the element
actually loads from, on Ubuntu 24.04 / Pop!\_OS with GStreamer 1.24 — **not**
from the package names one would assume. Guessing got this wrong once already:
`pulsesrc` was assumed to come from `gstreamer1.0-pulseaudio`, and the
resulting `.deb` refused to configure. It ships in `gstreamer1.0-plugins-good`.

| Element | Plugin `.so` | Package |
|---|---|---|
| `queue`, `valve`, `capsfilter`, `filesink` | `libgstcoreelements.so` | `libgstreamer1.0-0` |
| `videoconvert`, `videoscale` | `libgstvideoconvertscale.so` | `gstreamer1.0-plugins-base` |
| `audioconvert`, `audioresample`, `audiomixer` | `libgstaudio*.so` | `gstreamer1.0-plugins-base` |
| `pipewiresrc` | `libgstpipewire.so` | `gstreamer1.0-pipewire` |
| `pulsesrc` | `libgstpulseaudio.so` | **`gstreamer1.0-plugins-good`** |
| `videocrop` | `libgstvideocrop.so` | `gstreamer1.0-plugins-good` |
| `mp4mux` | `libgstisomp4.so` | `gstreamer1.0-plugins-good` |
| `aacparse` | `libgstaudioparsers.so` | `gstreamer1.0-plugins-good` |
| `h264parse` | `libgstvideoparsersbad.so` | `gstreamer1.0-plugins-bad` |
| `vah264lpenc` | `libgstva.so` | `gstreamer1.0-plugins-bad` |
| `openh264enc` | `libgstopenh264.so` | `gstreamer1.0-plugins-bad` |
| `voaacenc` | `libgstvoaacenc.so` | `gstreamer1.0-plugins-bad` |
| `x264enc` | — | `gstreamer1.0-plugins-ugly` |
| `fdkaacenc` | `libgstfdkaac.so` | `gstreamer1.0-fdkaac` |
| `avenc_aac` | `libgstlibav.so` | `gstreamer1.0-libav` |

Plus, outside GStreamer:

| Requirement | Package | If missing |
|---|---|---|
| PipeWire | `pipewire` | no capture |
| A ScreenCast portal | `xdg-desktop-portal-cosmic` (or wlr/gnome/kde) | permission cannot be granted |
| GPU driver for wgpu | `libvulkan1` + a Mesa driver | falls back to software rendering |

**Encoders need no dependency line of their own.** `h264parse` makes
`gstreamer1.0-plugins-bad` mandatory, and that same package ships
`vah264lpenc`, `openh264enc` *and* `voaacenc` — so requiring it guarantees both
an H.264 and an AAC encoder exist. Better ones (`gstreamer1.0-vaapi`,
`gstreamer1.0-plugins-ugly`, `gstreamer1.0-libav`) are `Recommends`, because
the recorder walks the profile-specific preference order and takes the first
installed encoder. On the development machine only
`vah264lpenc` and `openh264enc` are present — `x264enc` and `vah264enc` are
not — so the fallback chain is load-bearing rather than theoretical.

The library dependencies are **computed** by `dpkg-shlibdeps` in
`packaging/build-deb.sh` rather than hand-listed. GStreamer plugins are
`dlopen`ed, so shlibdeps cannot see them; those are the rows above.

The right failure mode when nothing is found is the current one: a clear
"no H.264 encoder found in the GStreamer registry" at start, not a broken file
later. There is now also a `--check` flag that reports the whole matrix without
recording anything.

---

## 4. Bundled in the binary

Nothing here needs to exist on the user's machine:

| Asset | How |
|---|---|
| Geist ExtraBold, Inter, Inter Bold, IBM Plex Mono Bold | `include_bytes!` in `src/theme.rs` |
| Lucide icon font | `include_bytes!` in `src/icons.rs` |
| The tray icon | drawn pixel by pixel in `src/tray.rs`, no icon theme needed |
| The app icon | `assets/cosmic-recorder.svg`, installed by the package |

Using an icon *font* rather than an icon *theme* is what keeps the UI identical
across desktops, and drawing the tray pixmap by hand is what stops the
indicator depending on a themed icon being installed. Both are deliberate.

---

## 5. Build-time

| Requirement | Notes |
|---|---|
| Rust ≥ 1.85 | `edition = "2024"` |
| GStreamer **development** headers | `libgstreamer1.0-dev` — the `gstreamer` crate links against the C library |
| `pkg-config` | to find them |
| network + `git` | **only** for the applet's `libcosmic` git dependency |

That last row is the remaining build-reproducibility gap. `libcosmic` is now
pinned to an explicit `rev` so the build is deterministic, but a fully offline
build still needs `cargo vendor`.
