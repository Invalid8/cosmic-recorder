# GStreamer (`gstreamer` 0.23 → GStreamer 1.24)

`gstreamer = "0.23"` — Rust bindings over the C library. The crate is a thin
GObject binding: nearly every type maps 1:1 onto a `GstXxx`, so the upstream C
documentation applies directly, and anything expressible in a `gst-launch-1.0`
command line is expressible here.

This is the layer that actually produces the video file. Everything else in
the project is chrome around it.

---

## 1. What the pipeline is

The recorder builds this graph (`src/recorder.rs`):

```
pipewiresrc fd=<portal fd> path=<node id> do-timestamp=true
  → queue (max-size-buffers=5)
  → videoconvert
  → [videocrop]                 ← only when recording a region
  → [videoscale + caps]         ← only when a quality cap applies
  → queue
  → <H.264 encoder>
  → h264parse
  → queue ──────────────────────┐
                                 ├→ mp4mux → filesink location=<out.mp4>
  pulsesrc (mic and/or monitor) │
  → queue (2 s)                  │
  → audioconvert → audioresample │
  → [audiomixer]                 ← only for "mic + system"
  → <AAC encoder> → aacparse → queue ┘
```

### Why each element is there

| Element | Reason it is in the graph |
|---|---|
| `pipewiresrc` | The portal does not hand us frames; it hands us a **PipeWire file descriptor and a node id**. `pipewiresrc` is the only element that can consume those. `fd=` and `path=` are exactly those two values. |
| `do-timestamp=true` | PipeWire buffers arrive without usable PTS for our purposes. This makes the source stamp each buffer with the pipeline running time, which is what keeps audio and video in sync. |
| `queue` after each source | **This is the most important non-obvious element.** `mp4mux` waits for whichever input branch is furthest behind. That back-pressures the *other* branch's source. Live sources cannot wait: `pulsesrc` overruns its ring buffer and drops samples (audible crackle), `pipewiresrc` drops frames. The queues give each branch slack to absorb an encoder hiccup. Video is capped by *buffer count* (raw 1080p is ~8 MB a frame, so a time-based cap would eat gigabytes); audio is capped by *time* (2 s of raw audio is cheap). |
| `videoconvert` | The portal stream format is negotiated by the compositor and is commonly `BGRx`/`BGRA` (RGBA here). H.264 encoders want `I420`/`NV12`. This does that conversion. `n-threads=0` means "use as many threads as there are cores". |
| `videorate` + caps | **Not a quality tweak — without it a recording is shorter than the time it ran for.** See §4a. |
| `videocrop` | Region recording. Takes **left/right/top/bottom insets**, not an x/y/w/h rectangle — see §4. |
| `videoscale` + a caps filter | The quality cap. `videoscale` alone does nothing; it needs a downstream caps filter stating the target size, which is why the two always appear together. |
| `h264parse` / `aacparse` | Muxers need properly framed, parsed elementary streams with codec headers. Without these `mp4mux` often produces a file that plays in nothing but `ffplay`. |
| `mp4mux` | The container. **Writes its header (the `moov` atom) only on EOS.** This single fact drives the entire stop path — see §3. |
| `filesink` | Writes bytes. Nothing clever. |

---

## 2. Building the pipeline: `parse::launch` vs. programmatic

The code currently uses `gst::parse::launch(&description)` — it formats a
`gst-launch-1.0` string and hands it to the parser.

**This is a real liability, not a style preference.** The parser tokenises on
whitespace, so any value containing a space destroys the pipeline:

```
filesink location=/home/me/My Videos/recording.mp4
                            ^ parser starts a new element here
→ WARNING: erroneous pipeline: syntax error
```

`dirs::video_dir()` returns a localised path on many systems, and the save
folder is user-configurable, so this is reachable in normal use, not a
theoretical edge case. Verified against GStreamer 1.24.

The alternative is `gst::ElementFactory::make("filesink").property("location", path)`
plus `gst::Element::link_many`. It is more code, but:

- property values are passed as typed values, so **no quoting or escaping
  exists at all**;
- you keep a typed handle on each element instead of looking it up later by
  string name (`pipeline.by_name("micsrc")`);
- a failure to create an element names *that element* instead of reporting
  "syntax error" for the whole string;
- pad probes (needed for correct pause, §5) need element handles anyway.

`parse::launch` is the right tool for prototyping a pipeline. It is the wrong
tool once the pipeline contains user-supplied strings.

---

## 3. Lifecycle: states, the bus, and why EOS is mandatory

GStreamer elements move through `Null → Ready → Paused → Playing`. The
recorder sets `Playing` to start and `Null` to tear down.

Between those, it watches the **bus** — the pipeline's asynchronous message
channel. `bus.stream_filtered(&[Error, Eos])` turns it into a Rust `Stream`,
which is then `select!`ed against the stop signal. Watching the bus is what
turns "the encoder died 40 seconds in" from *a silently truncated file* into
*an error the user sees*.

### The EOS rule

```
pipeline.send_event(gst::event::Eos::new());
// then wait for MessageView::Eos on the bus
```

`mp4mux` buffers the index and header in memory and flushes them when the
stream ends. Kill the process, or set `Null` without EOS, and you get an mp4
with sample data but **no `moov` atom** — a file no player will open. This is
why:

- stopping is a two-step dance (send EOS, *then* wait for the bus to confirm,
  with a 6-second timeout);
- a **paused** pipeline is forced back to `Playing` before EOS is sent — a
  paused pipeline cannot push the event through;
- the "force stop" path deliberately deletes the output file, because a
  force-stopped recording is by definition unplayable.

**Tunable:** the 6-second EOS timeout in `run_until_stopped`. Long recordings
on slow disks can legitimately need longer; the cost of raising it is that a
genuinely hung pipeline takes longer to give up on.

---

## 4. `videocrop` semantics — the classic mistake

`videocrop` does **not** take a rectangle. It takes four insets:

```
videocrop left=L right=R top=T bottom=B
```

To keep a `w × h` region at `(x, y)` out of a `W × H` frame:

```
left = x        right  = W - x - w
top  = y        bottom = H - y - h
```

Two constraints ride along:

- **Even dimensions.** H.264 chroma is subsampled 2×2, so the resulting width
  and height must be even. `crop_values` masks with `& !1`. The masking only
  ever *shrinks* the region — which is why the on-screen region border can be
  drawn just outside the rectangle and be guaranteed not to appear in the
  video.
- **Coordinate space.** The region is measured in the overlay's *logical*
  pixels; the crop must be in *stream* pixels. `Region::scaled` does that
  conversion, and it is only correct if the reference size passed in is the
  size of the same output the portal is streaming.

**Tunable:** whether to crop at all. An alternative is to ask the compositor
for a smaller stream, but the ScreenCast portal has no region parameter — the
portal always gives a whole output or window, so cropping downstream is the
only option available.

---

## 4a. `videorate` — why a screen recording needs a constant framerate

A screen-capture source is **variable rate by nature**: the compositor sends a
frame only when something changes. Recording an idle desktop at a negotiated
60 fps might deliver 2 frames a second.

The trap is what happens to those frames' timestamps. They come out evenly
spaced at the *caps* framerate, so a gap in capture becomes a gap that is
**removed from the timeline** rather than preserved. Measured on this project
before the fix: 60 seconds of recording a mostly-static screen produced a
**25.8 second file**.

```
videorate ! video/x-raw,framerate=30/1
```

`videorate` reconciles the two: it duplicates the last frame to fill gaps and
drops surplus frames when the screen is busy, emitting exactly the requested
rate. One second of wall time becomes one second of video. Duplicated frames
cost almost nothing, because H.264 encodes an unchanged frame as a near-empty
P-frame — the fixed file was in fact *smaller* than the broken one, since it
also dropped from 60 fps to 30.

Two placement rules:

- **After `videoconvert`, not before.** The source may negotiate a format or
  memory type (`video/x-raw(memory:DMABuf)`) that `videorate` cannot handle;
  letting `videoconvert` normalise first avoids a negotiation failure.
- **Before the encoder**, obviously — the encoder needs the constant rate.

`videorate` needs a *second* frame before it can emit the first (it must know
the interval), so on a completely idle screen the first frame can be a second
late. That is why `NO_FRAME_TIMEOUT` is generous.

**Tunable:** `FRAMERATE`, currently 30 — the screen-recording norm, and what
`key-int-max=120` (a keyframe every ~4 s) already assumes. Raising it to 60
doubles encoding work and file size for motion that is rarely there.

## 5. Pause — what "pause" should mean and why `set_state(Paused)` is wrong

The code implements pause as `pipeline.set_state(gst::State::Paused)`.

For a *file playback* pipeline that is exactly right. For a **live capture**
pipeline it is not, and this is a genuine defect rather than a nitpick:

- Live sources (`pipewiresrc`, `pulsesrc`) do not stop producing when the
  pipeline is paused; they keep running and their data is discarded or their
  buffers overrun.
- The pipeline clock keeps advancing. On resume, buffer timestamps continue
  from the *wall-clock* position, so the muxer sees a hole equal to the pause
  duration. The resulting file has a frozen frame lasting the whole pause,
  and audio that has drifted out of sync by the same amount.

The correct shape for a live pipeline is:

1. keep the pipeline in `Playing`;
2. drop buffers while paused — either a `valve drop=true` element per branch,
   or a blocking pad probe;
3. **subtract the accumulated pause duration from the PTS/DTS of every buffer
   afterwards**, so the timeline closes up instead of leaving a gap.

Step 3 is the one that is easy to forget and is the difference between "pause
works" and "pause produces a broken file". `gst::Pad::add_probe` with
`PadProbeType::BUFFER` gives the hook; `buffer.make_mut().set_pts(pts - offset)`
does the shift.

---

## 6. Encoder selection

```rust
const VIDEO_ENCODERS: &[(&str, &str)] = &[
    ("vah264lpenc",  "bitrate=8000 key-int-max=120"),
    ("vah264enc",    "bitrate=8000 key-int-max=120"),
    ("x264enc",      "tune=zerolatency speed-preset=veryfast bitrate=8000 key-int-max=120"),
    ("openh264enc",  "rate-control=bitrate bitrate=8000000"),
];
```

`gst::ElementFactory::find(name)` asks the plugin registry whether an element
exists, so the list degrades gracefully across machines. Order is
hardware-first.

The property strings are not decoration — the defaults are tuned for *file
transcoding* and misbehave on live capture:

- `x264enc` defaults to multi-frame lookahead, which buffers whole seconds and
  stalls the pipeline. `tune=zerolatency` disables it.
- `openh264enc` defaults to **128 kbit/s**, which looks like a fax. Note its
  `bitrate` is in **bit/s** while every other encoder here uses **kbit/s** —
  hence `8000` vs `8000000`.
- VA-API encoders ignore `bitrate` under CQP rate control, so setting it is
  harmless where it does not apply and correct where it does.
- `key-int-max=120` — a keyframe every ~4 s at 30 fps. Lower values make the
  file seekable and more robust to truncation, at a size cost.

**Tunables here, in rough order of user-visible impact:**

| Knob | Effect |
|---|---|
| `bitrate` | Fixed 8 Mbit/s regardless of resolution. Fine for 1080p, thin for 4K, wasteful for 720p. Scaling it with pixel count would be a straightforward improvement. |
| `key-int-max` | Seek granularity and crash resilience vs. file size. |
| Encoder order | Adding `nvh264enc` / `qsvh264enc` would widen hardware coverage. |
| Codec | Swapping H.264 for `vah265enc`/`x265enc` (smaller files, worse compatibility) or VP9/AV1 (`webm`) means changing the parser and muxer to match. |
| `speed-preset` | `veryfast` favours CPU headroom over compression. |

On the development machine only `vah264lpenc` and `openh264enc` are present —
`x264enc` (from `gstreamer1.0-plugins-ugly`) and `vah264enc` are not installed.
The fallback chain is therefore load-bearing, not theoretical.

---

## 7. Audio

`pulsesrc` is used rather than `pipewiresrc` for audio. PipeWire ships a
PulseAudio-compatible server, so `pulsesrc` works and gives us a stable
`device=` naming scheme:

- microphones are sources — `alsa_input.…__source`
- system audio is the **monitor of a sink** — `alsa_output.…__sink.monitor`

`buffer-time=2000000` (2 s) makes the source resilient to scheduling jitter.

Mixing mic and system audio uses `audiomixer` (not the deprecated `adder`):
`audiomixer` resamples and time-aligns its inputs, `adder` just sums samples
and requires identical formats — which two different devices will not have.

### Device enumeration without shelling out

The project historically ran `pactl --format=json list sources` and parsed the
output. **GStreamer already provides this**, through the same library we
already link:

```rust
let monitor = gst::DeviceMonitor::new();
monitor.add_filter(Some("Audio/Source"), None);
monitor.add_filter(Some("Audio/Sink"), None);
monitor.start()?;
for device in monitor.devices() {
    device.display_name();                       // "…Digital Microphone"
    device.properties()?.get::<String>("node.name")?;  // pulse device= string
    device.properties()?.get::<bool>("is-default")?;   // replaces `pactl get-default-*`
}
```

Verified on this machine: `node.name` is byte-identical to the name
`pulsesrc device=` expects, `display_name()` matches what COSMIC's sound
settings shows, and `is-default` removes the need for
`pactl get-default-source` / `get-default-sink`. See
[../runtime-dependencies.md](../runtime-dependencies.md).

---

## 8. Threading

`gst::init()` must be called before any other GStreamer call. It is safe to
call repeatedly.

The pipeline runs on **its own threads**, created by GStreamer, not on the
tokio runtime. Tokio's only involvement is `bus.stream_filtered()` (an async
adapter over the bus) and the `select!` that waits on it. This is why a stalled
encoder can block frames without freezing the UI — different threads entirely.

The corollary: anything touching `pipeline` from an async task is doing a
cross-thread call into a GObject. That is fine — `gst::Pipeline` is `Send +
Sync` — but state changes are asynchronous, so `set_state` returning `Ok`
means *accepted*, not *completed*.
