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
  → videorate + 30/60 fps caps
  → [videocrop]                 ← only when recording a region
  → [videoscale + caps]         ← only when a resolution cap applies
  → valve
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
| `videorate` + caps | Preserves wall-clock duration and provides the selected constant 30/60 fps output. See §4a. |
| `videocrop` | Region recording. Takes **left/right/top/bottom insets**, not an x/y/w/h rectangle — see §4. |
| `videoscale` + a caps filter | The resolution cap. High uses Catmull-Rom, Maximum gamma-aware Lanczos with sharpening; `videoscale` still needs downstream size caps to do work. Note `sharpen` only applies to the lanczos/sinc family — setting it alongside `catrom` is inert, confirmed by byte-identical output at sharpen 0.0 and 1.0. |
| `h264parse` / `aacparse` | Muxers need properly framed, parsed elementary streams with codec headers. Without these `mp4mux` often produces a file that plays in nothing but `ffplay`. |
| `mp4mux` | The container. **Writes its header (the `moov` atom) only on EOS.** This single fact drives the entire stop path — see §3. |
| `filesink` | Writes bytes. Nothing clever. |

---

## 2. Building the pipeline: `parse::launch` vs. programmatic

The original recorder used `gst::parse::launch(&description)` — it formatted a
`gst-launch-1.0` string and handed it to the parser.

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

The current code instead builds each element with `gst::ElementFactory::make`,
sets typed properties, and links the elements programmatically. It is more
code, but:

- property values are passed as typed values, so **no quoting or escaping
  exists at all**;
- you keep a typed handle on each element instead of looking it up later by
  string name (`pipeline.by_name("micsrc")`);
- a failure to create an element names *that element* instead of reporting
  "syntax error" for the whole string;
- pad probes (needed for correct pause, §5) need element handles anyway.

`parse::launch` remains useful for prototyping, but not once a pipeline contains
user-supplied paths and device identifiers.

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

The frame rate is user-selectable. High-quality configurations default to 60
fps; 30 fps remains available when CPU/GPU usage and file size matter more than
motion smoothness. The keyframe interval is calculated as four seconds at the
selected frame rate.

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

The order is **hardware first, always**. Software encoding competes for CPU
with whatever is on screen, so putting x264 ahead of a hardware encoder makes
the recorder stutter the very thing it is recording — on a 15 W laptop at
1080p60 this is not subtle. High and Maximum prefer the full-feature VA
encoder, then `vaapih264enc`, then low-power VA, then NVENC/QSV; x264 and
OpenH264 are the last two rungs. Balanced puts low-power VA first for a
lighter GPU load.

`vaapih264enc` is in the ladder despite being the older plugin because on Intel
hardware where the newer `va` plugin ships only the low-power encoder, it is a
second hardware option — and a more responsive one. Measured on UHD 620 with a
noise pattern, `vaapih264enc` moves from 75 MB at QP 18 to 46 MB at QP 30, while
`vah264lpenc` barely moves (51 MB to 49 MB): the low-power engine largely
ignores the quantizer it is given.

Each implementation has different controls, so the recorder does not send one
generic property list to all of them:

- **VA encoders** (`vah264enc`, `vaapih264enc`, `vah264lpenc`) always use
  **constant QP**, and the bitrate is not sent to them at all.

  This is deliberate and was arrived at the hard way. `vah264lpenc` exposes
  `rate-control` with exactly one value, `cqp`, and rejects anything else
  outright. `vaapih264enc` is worse: its enum advertises `cbr`, `vbr`,
  `vbr_constrained`, `icq` and `qvbr`, it *accepts* every one of them as a
  property — and then every one fails at runtime on UHD 620 with
  `not-negotiated`. Only `cqp` encodes.

  **A property that sets cleanly is not evidence the driver implements the
  mode.** There is no way to find out short of running the pipeline, and the
  only pipeline available is the user's actual recording. So the recorder does
  not gamble: CQP everywhere, with `qpi`/`qpp`/`qpb` on the `va` plugin and
  `init-qp`/`qp-ip`/`qp-ib` on the older `vaapi` one. Constant quality is the
  better fit for screen capture regardless — there is no bitrate budget to
  meet, only a picture to keep readable.
- `x264enc` uses constant-quality mode at Q23/Q20/Q17 for
  Balanced/High/Maximum. **No bitrate is set**: x264 ignores it under
  `pass=qual`. `zerolatency` prevents live-pipeline stalls while progressively
  slower presets spend more CPU on the higher profiles.
- `openh264enc` uses screen-content mode, medium/high complexity, bitrate
  control and a profile-dependent maximum QP. Its bitrate is expressed in
  bit/s rather than kbit/s. Up to four auto-sized slices allow it to encode on
  multiple CPU threads instead of becoming a single-core bottleneck.

**`set_arg` returns whether the value took, and never panics.** This is not
defensive style, it is a crash fix: `set_property_from_str` panics on a value
the property's enum does not contain, and an earlier revision sent
`rate-control=cbr` to a CQP-only `vah264lpenc`, killing the recorder the moment
a Balanced recording started. Checking that the property exists is not enough —
the *value* has to be checked against the property's type too, because the same
element name accepts different enum values on different drivers and GStreamer
versions. Where a property is genuinely optional, `try_arg` discards the result
explicitly.

The same property indirection covers the `va` and `vaapi` plugins spelling
things differently — `key-int-max` vs `keyframe-period`, `target-usage` vs
`quality-level`. Both names are offered; the absent one is skipped.

A downstream H.264 caps filter requests High Profile, which keeps CABAC and 8×8
transforms available instead of letting an encoder fall back to the less
efficient constrained-baseline profile. **It is added only where the encoder's
factory advertises High in its src pad template**, because asking for a profile
an encoder cannot produce is a negotiation failure — the recording does not
start at all — rather than a quiet downgrade. Every encoder in the ladder
advertises High on the development machine; the check exists because the
fallback chain is there precisely for machines that differ.

Bitrate is calculated from `width × height × fps × bits-per-pixel`, then
clamped per profile. That preserves approximately constant bit allocation per
pixel as resolution and frame rate rise. The startup log reports the encoder,
profile, geometry, frame rate and target chosen for each recording.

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
