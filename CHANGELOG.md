# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[semantic versioning](https://semver.org/).

## [0.3.2] — 2026-11-26

The dock stays on screen while you move it: no blank at either end of a drag,
no jump when it lands. The settings panel fits beside the dock wherever it
sits.

### Fixed

- Dragging the dock blanked it when the drag began and again when it was
  dropped, because the bar's own surface grew to fill the screen and shrank
  back. The drag now happens on a separate fullscreen surface that draws the
  bar under the cursor; the bar surface never changes size, and on drop it
  moves to where the bar already is on screen. A click that places a bar
  following the cursor no longer lands on the button under it.
- The settings panel was cut off when the dock sat near the middle of the
  screen: at 1.5× on a 1080p display its nine rows needed more room than
  there was above or below the dock. It is now two columns, as wide as the
  dock and about two thirds the height, and opens on whichever side fits. The
  dock and the panel share one fixed width, so the bar also no longer changes
  width when its capture label does.
- Settings panels appeared at once instead of growing out of the dock: the
  reveal waited for a resize event that a newly opened surface never sends.

## [0.3.1] — 2026-11-26

A reliability release: a recording no longer hangs or is lost when the screen
capture dies, and closing a settings panel no longer makes the dock flash.

### Fixed

- Stopping a recording could hang forever, leaving a zero-byte file and a dock
  stuck on "Saving…" until a force-stop. When the screen capture had died, the
  muxer waited on video indefinitely, the audio branch backed up behind it, and
  sending EOS blocked inside `pulsesrc` — on the async runtime, so neither the
  finalize timeout nor force-stop could run. The video branch is now ended
  directly, downstream of `pipewiresrc`, and every blocking GStreamer call runs
  off the runtime.
- A recording whose screen capture died mid-way was either lost outright or
  reported "Saved" with the picture frozen from that point on. The recorder now
  notices when COSMIC's screencast portal goes away, finalizes on its own and
  keeps what was captured, saying the capture ended early. Early builds of
  `xdg-desktop-portal-cosmic` 1.11 crashed a second or two into every
  screencast (`create_frame sent before the previous frame was destroyed`,
  [xdg-desktop-portal-cosmic#384](https://github.com/pop-os/xdg-desktop-portal-cosmic/issues/384));
  the portal is fixed upstream, but any crash of it is handled the same way.
- Closing a settings panel or picker made the dock flash, because the bar had
  to shrink back from the panel's height and the compositor briefly showed the
  old buffer at the new size. Panels now have their own surface: closing one
  removes it and leaves the bar untouched. The dock also stays where you put it
  on short screens, where the panel used to push it down.

## [0.3.0] — 2026-09-04

The quality release: recordings pick a real hardware encoder, honour a
Balanced/High/Maximum profile alongside the resolution cap, and run at a
chosen 30 or 60 fps. Several encoder configurations that would have refused
to start a recording — or aborted one mid-way — are fixed.

### Added

- Balanced, High and Maximum recording profiles, independent of the existing
  native/1080p/720p resolution cap.
- A persistent 30/60 fps setting in both the graphical app and CLI. New and
  migrated configurations default to High at 60 fps.
- Startup diagnostics report the chosen encoder, output geometry, frame rate,
  profile and target bitrate.

### Fixed

- Starting a Balanced recording could abort the recorder outright. Setting an
  encoder property from a string panics when the driver's enum does not contain
  that value, and `vah264lpenc` offers only constant-QP rate control on Intel
  low-power hardware. Property values are now checked before being applied.
- Recording profiles had no effect on VA-API encoders, which run in constant-QP
  mode where bitrate and maximum QP are both ignored. The per-frame quantizers
  are now set from the profile instead, under both the `va` and `vaapi`
  spellings.
- Hardware encoders are no longer passed over in favour of software x264, which
  competed for CPU with whatever was being recorded.
- `sharpen` is no longer set alongside Catmull-Rom scaling, where `videoscale`
  ignores it, nor `bitrate` on x264 under constant quality, where x264 does.
- High Profile is now requested only from encoders that advertise it. Asking an
  encoder for a profile it cannot produce fails negotiation outright, so on such
  hardware no recording would have started.

### Changed

- H.264 encoders are tuned individually: quality-oriented VA-API settings,
  constant-quality x264, and screen-content OpenH264 settings replace the old
  generic property list. OpenH264 can use up to four encoding threads.
- The encoder list gained `vaapih264enc`, `nvh264enc` and `qsvh264enc`. The
  first gives Intel machines a second hardware option where the newer `va`
  plugin ships only the low-power encoder, and it responds far better to the
  quantizer than that encoder does.
- VA-API encoders are no longer asked for a bitrate rate-control mode. They
  accept the property and then fail to encode, which would have surfaced as a
  recording that refused to start.
- Audio settings now follow the recording profile: AAC at 128/192/256 kbit/s
  and resampler quality 4/8/10 for Balanced/High/Maximum. Every branch is
  pinned to 48 kHz stereo so a mono microphone and a stereo monitor mix
  predictably.
- `mp4mux` writes headers first (`faststart`), so a finished recording seeks
  and streams without reading to the end of the file.
- Recording microphone and system audio together no longer downmixes to mono.
  `audiomixer` negotiates its output with whatever is downstream, and the AAC
  encoder accepts a single channel, so the format has to be pinned after the
  mixer as well as before it.
- Bitrate now scales with pixels per second and profile instead of the square
  root of frame size, preserving bits per pixel at higher resolutions and
  frame rates.
- High and Maximum resolution caps use Catmull-Rom/Lanczos scaling rather than
  the default bilinear filter.
- `videoconvert` now precedes `videorate`, so compositor DMABuf formats are
  normalised before the constant-frame-rate stage.

## [0.2.0] — 2026-07-26

The stabilisation release: the recording engine no longer leaks capture
sessions, no longer corrupts files on quit or pause, and no longer breaks on a
save folder with a space in its name. The app also stopped depending on
external programs being installed.

### Fixed

- **Recordings were much shorter than the time they ran for.** The compositor
  sends a frame only when the screen changes, but those frames came out evenly
  spaced at the caps framerate — so idle time was silently compressed out of the
  timeline instead of preserved. Measured: 60 s of recording produced a **25.8 s
  file**. A `videorate` stage now pins the output to a constant 30 fps,
  duplicating frames to fill gaps, so wall time and video duration match.
  Verified: 150 s recording → 149.87 s file, audio and video within 30 ms. The
  file is also smaller than before, since 60 fps was wasted on a screen that
  rarely changes that fast.
- **An empty recording could be reported as "Saved".** If the capture stream was
  granted but delivered no frames, `mp4mux` wrote a zero-byte file and the
  recording reported success. A recording now fails with an actionable message
  if no frame arrives within 8 s, and the output is rejected if it is too small
  to be playable.
- **A save folder containing a space produced no recording at all.** The
  pipeline was assembled as a `gst-launch` string, and its parser tokenises on
  whitespace — so `~/My Videos` was a syntax error. The pipeline is now built
  element by element, with paths and device names passed as typed property
  values.
- **Every recording leaked a live screen-capture session.** ashpd's `Session`
  has no `Drop` impl and its D-Bus connection is process-wide, so dropping the
  handle closed nothing: the compositor kept capturing until the app exited,
  once per recording. Sessions are now closed on every exit path.
- **The dock appeared in the finished video after a force-stop.** The UI was
  revealed the moment the abort was *requested*, while the pipeline was still
  running. It now stays hidden until the pipeline confirms it is dead.
- **The screen-share permission dialog was captured on first run.** The portal
  was negotiated inside the recording, so the dialog appeared after the
  countdown had already finished. It is now negotiated before the countdown.
- **Terminating mid-recording left an unplayable file.** The process exited
  without sending EOS, so `mp4mux` never wrote its header. This applied both to
  the Quit button *and* to `SIGTERM`/`SIGINT`, which had no handler at all — so
  a logout, a shutdown or a plain `kill` corrupted the recording. Every
  termination path now finalises the file first, bounded by a timer.
- **Pause corrupted the timeline.** Pausing a *live* pipeline does not stop
  live sources or the clock, so the file gained a frozen frame and desynced
  audio for the length of the pause. Pause now drops buffers and shifts
  subsequent timestamps, leaving no gap. Verified: 13 s of recording with 6 s
  paused yields a 7.25 s file, not a 13 s one.
- **Audio devices were indistinguishable in the settings dropdowns.** Hardware
  descriptions share long prefixes — both microphones here are "Cannon Point-LP
  High Definition Audio Controller …", differing only in the last two words —
  so truncating them to fit the select rendered them identically and the
  headset mic could not be picked. Names now drop the words every device
  shares, and shorten by cutting the *middle* rather than the tail, since
  device names often differ only in their last word ("HDMI / DisplayPort 1/2/3
  Output"). Selection also carries its own identity, so two devices that still
  render alike remain distinct choices.
- **A stale pidfile could signal an unrelated process.** `--stop` checked only
  that the pid existed, and the kernel recycles pids. It now verifies the
  process is actually this program.
- Every tray menu click leaked a zombie process, and every region recording
  could orphan a click-through overlay that no longer had a parent.
- **The microphone recorded silence.** PipeWire's `stream-restore` module
  remembers volume and mute *per application name*, so toggling the mic chip
  off once made it remember "cosmic-recorder = muted" — and every later
  recording then started muted, silently, including runs that never touch the
  mute control. Nothing in the UI showed it, and changing the selected device
  made no difference because the *stream* was muted, not the device. Mute is
  now re-asserted once the pipeline reaches PLAYING, which is when
  stream-restore applies its remembered value.
- **The region border could appear in the recording.** The border box was
  clamped to the screen, so a region within 7 px of a screen edge had the
  border drawn *inside* the recorded rectangle. Each edge is now drawn
  separately and only where there is room outside the region.
- `crop_values` could panic on a degenerate stream size.
- The save folder is created if it has been moved or deleted since it was
  chosen, instead of failing opaquely at pipeline start.
- **COSMIC's shortcut config was edited by string splicing.** `rfind('}')`
  could match a brace inside a `Spawn("…")` command, and appending to a file
  whose last entry lacked a trailing comma produced invalid RON — breaking
  every custom shortcut the user has. It is now split into top-level entries
  by a scanner that tracks nesting *and* string literals, and re-emitted
  byte-identically. Added `--remove-shortcut`, so uninstalling no longer
  leaves a shortcut pointing at a missing binary.
- **The `.deb` would not configure.** It declared a dependency on
  `gstreamer1.0-pulseaudio`, which is not where `pulsesrc` ships on Ubuntu
  24.04 — it is in `gstreamer1.0-plugins-good`. Plugin dependencies are now
  verified with `dpkg -S` against the `.so` each element actually loads, and
  library dependencies are computed by `dpkg-shlibdeps` rather than
  hand-listed.

- **A region selected on one display could be cropped from another.** With two
  monitors the selection overlay and the granted capture stream can be
  different displays, whose coordinates do not agree. The recording now fails
  with a clear message rather than silently recording the wrong pixels.

- **Devices plugged in after launch never appeared.** The capture-device list
  was read once at startup, so a headset or USB microphone connected later was
  missing from the dropdowns until the app was restarted. Opening settings now
  re-enumerates, off the UI thread. A configured device that has since been
  unplugged also falls back to the system default, rather than failing the next
  recording on a device that is no longer there.

### Changed

- **No more shelling out to other programs.** `pactl` (audio devices),
  `cosmic-randr` (screen size) and `kill` (signals) are replaced by GStreamer's
  own device registry, a direct `wl_output`/`xdg_output` query, and `libc::kill`
  — all from libraries the project already links. See
  [docs/runtime-dependencies.md](docs/runtime-dependencies.md).
- Video bitrate scales with output resolution instead of being fixed at
  8 Mbit/s.
- `--ui-state` and the staged preview data it renders are behind a `dev-ui`
  cargo feature, off by default, so a fabricated recording cannot reach a user.
- `libcosmic` is pinned to an explicit git revision.
- The product name is "Cosmic Recorder" everywhere; the desktop entry no longer
  says "Cosmo Recorder".

### Added

- `--version` and `--check`. The latter reports which GStreamer elements,
  encoders and audio devices this machine actually has, without recording
  anything.
- `docs/` — how each library is used here, what is tunable, and a catalogue of
  known defects with causes.
- `packaging/build-deb.sh` and a GPL-3.0-or-later `LICENSE`.

## [0.1.0]

Initial version: floating dock, region and full-screen capture, mic/system/
mixed audio, pause, quality cap, panel indicator, COSMIC panel applet, CLI
mode.

[0.3.2]: https://github.com/Invalid8/cosmic-recorder/releases/tag/v0.3.2
[0.3.1]: https://github.com/Invalid8/cosmic-recorder/releases/tag/v0.3.1
[0.3.0]: https://github.com/Invalid8/cosmic-recorder/releases/tag/v0.3.0
[0.2.0]: https://github.com/Invalid8/cosmic-recorder/releases/tag/v0.2.0
