//! Recording engine: portal negotiation + GStreamer pipeline.
//!
//! A recording is two phases, and they are deliberately separate:
//!
//! * [`open_portal_stream`] negotiates with xdg-desktop-portal. This is the
//!   step that can show COSMIC's "Share your screen?" dialog, so callers do it
//!   *before* any countdown — otherwise the dialog appears on screen while the
//!   recording is nominally running, and lands in the video.
//! * [`record`] takes the granted [`PortalStream`] and runs the pipeline to
//!   completion. `started` fires once frames are flowing; dropping a value into
//!   `stop` triggers a clean EOS finalize (mp4mux only writes its header on
//!   EOS, so skipping it leaves an unplayable file).
//!
//! The pipeline is built element by element rather than from a `gst-launch`
//! string. That is not a style choice: the launch parser tokenises on
//! whitespace, so a save folder containing a space ("~/My Videos") produced a
//! syntax error and no recording at all.

use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use gstreamer as gst;
use gstreamer::prelude::*;
use tokio::sync::{mpsc, oneshot};

/// A screen region in logical pixels, relative to the recorded output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    /// Parse `"X,Y,WxH"` (e.g. `"100,200,1280x720"`).
    pub fn parse(s: &str) -> Result<Self> {
        let err = || anyhow::anyhow!("region must be X,Y,WxH — e.g. 100,200,1280x720");
        let mut parts = s.splitn(3, ',');
        let x = parts.next().ok_or_else(err)?.trim().parse()?;
        let y = parts.next().ok_or_else(err)?.trim().parse()?;
        let (w, h) = parts
            .next()
            .ok_or_else(err)?
            .trim()
            .split_once('x')
            .ok_or_else(err)?;
        Ok(Self {
            x,
            y,
            width: w.parse()?,
            height: h.parse()?,
        })
    }

    /// Rescale from `reference` coordinate space into `target` space.
    /// Identity when both spaces match (the scale-1.0 case).
    fn scaled(self, reference: (u32, u32), target: (u32, u32)) -> Self {
        let sx = f64::from(target.0) / f64::from(reference.0.max(1));
        let sy = f64::from(target.1) / f64::from(reference.1.max(1));
        let scale = |v: u32, s: f64| (f64::from(v) * s).round() as u32;
        Self {
            x: scale(self.x, sx),
            y: scale(self.y, sy),
            width: scale(self.width, sx),
            height: scale(self.height, sy),
        }
    }

    /// Crop values (left, right, top, bottom) that cut a `stream_w`×`stream_h`
    /// frame down to this region, clamped to the frame and rounded so the
    /// result has even dimensions (required by H.264 encoders).
    ///
    /// Rounding only ever *shrinks* the kept area, which is what lets the
    /// on-screen region border sit just outside the rectangle and be
    /// guaranteed not to appear in the video.
    fn crop_values(&self, stream_w: u32, stream_h: u32) -> (u32, u32, u32, u32) {
        // A frame too small to hold an even 2×2 block cannot be cropped at
        // all; clamping below would panic on min > max.
        if stream_w < 2 || stream_h < 2 {
            return (0, 0, 0, 0);
        }
        let x = self.x.min(stream_w - 2);
        let y = self.y.min(stream_h - 2);
        let w = self.width.clamp(2, stream_w - x) & !1;
        let h = self.height.clamp(2, stream_h - y) & !1;
        (x, stream_w - x - w, y, stream_h - y - h)
    }
}

/// Which audio streams end up in the recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SoundMix {
    #[default]
    None,
    Mic,
    System,
    /// Both, blended through an audiomixer.
    MicAndSystem,
}

/// Output resolution cap. The video is scaled down (never up) to fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Quality {
    #[default]
    Native,
    P1080,
    P720,
}

impl Quality {
    fn max_height(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
        }
    }
}

// ── audio devices ────────────────────────────────────────────────────────

/// One capture device, as GStreamer's own device registry reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    /// Exactly the string `pulsesrc device=` expects.
    pub id: String,
    /// The description COSMIC's sound settings shows.
    pub label: String,
    pub is_default: bool,
}

/// Capture devices, from GStreamer's device registry.
///
/// `monitors` picks sink monitors (system audio) over real inputs (mics).
///
/// This used to shell out to `pactl` and parse its JSON. GStreamer — already
/// linked, since it is what plays the devices back — exposes the same data:
/// `node.name` is byte-identical to the pulse device string, `display_name`
/// is the same description sound settings shows, and `is-default` replaces
/// `pactl get-default-source` / `get-default-sink`.
pub fn list_devices(monitors: bool) -> Vec<AudioDevice> {
    if gst::init().is_err() {
        return Vec::new();
    }
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(
        Some(if monitors { "Audio/Sink" } else { "Audio/Source" }),
        None,
    );
    if monitor.start().is_err() {
        return Vec::new();
    }
    let mut devices = Vec::new();
    for device in monitor.devices() {
        let Some(props) = device.properties() else {
            continue;
        };
        let Ok(node) = props.get::<String>("node.name") else {
            continue;
        };
        // A source that is itself a monitor is system audio, not a microphone.
        if !monitors && node.ends_with(".monitor") {
            continue;
        }
        devices.push(AudioDevice {
            id: if monitors {
                format!("{node}.monitor")
            } else {
                node
            },
            label: device.display_name().to_string(),
            is_default: props.get::<bool>("is-default").unwrap_or(false),
        });
    }
    monitor.stop();
    devices
}

fn default_device(monitors: bool) -> Result<String> {
    list_devices(monitors)
        .into_iter()
        .find(|device| device.is_default)
        .map(|device| device.id)
        .with_context(|| {
            if monitors {
                "no default audio output found"
            } else {
                "no default microphone found"
            }
        })
}

// ── configuration ────────────────────────────────────────────────────────

/// Everything that configures one recording.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// `None` records the full stream the portal hands us.
    pub region: Option<Region>,
    /// The coordinate space `region` was measured in, if it wasn't stream
    /// pixels. The GUI overlay measures in logical pixels; on HiDPI displays
    /// those differ from the stream's physical pixels, so the region is
    /// rescaled once the actual stream size is known.
    pub region_reference: Option<(u32, u32)>,
    pub mix: SoundMix,
    /// Specific capture devices; `None` falls back to the system defaults.
    pub mic_device: Option<String>,
    pub system_device: Option<String>,
    pub quality: Quality,
    pub save_dir: Option<PathBuf>,
}

/// Runtime commands into an active recording.
#[derive(Debug, Clone, Copy)]
pub enum Control {
    SetMicMuted(bool),
    SetPaused(bool),
    /// Tear the pipeline down NOW — no EOS, no finalize. Used by force-stop
    /// so the capture cannot outlive the UI coming back on screen.
    Abort,
}

fn token_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cosmic-recorder")
        .join("restore-token")
}

/// Where this recording will be written. Creates the directory if the
/// configured one has been moved or deleted since it was chosen — otherwise
/// `filesink` fails at `Playing` with an opaque error.
fn output_path(save_dir: Option<&PathBuf>) -> Result<PathBuf> {
    let dir = save_dir
        .cloned()
        .or_else(dirs::video_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create the save folder {}", dir.display()))?;
    let name = format!(
        "recording-{}.mp4",
        chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")
    );
    Ok(dir.join(name))
}

// ── encoders ─────────────────────────────────────────────────────────────

/// How long to wait for the first frame before calling the capture broken.
///
/// Generous: the first frame can legitimately take a moment while the
/// compositor sets the stream up, and on a completely idle screen `videorate`
/// needs a second frame before it starts emitting.
const NO_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Below this, the output cannot contain a playable recording. A valid mp4
/// needs its `ftyp`/`moov`/`mdat` boxes plus at least one encoded frame, which
/// is comfortably over a kilobyte even for a fraction of a second.
const MIN_USABLE_OUTPUT: u64 = 1024;

/// Frames per second written to the file.
///
/// The capture side is variable — the compositor sends a frame only when the
/// screen changes — so this is the rate `videorate` normalises to, by
/// duplicating or dropping frames. 30 is the screen-recording norm and is what
/// the encoders' `key-int-max=120` (a keyframe every ~4 s) already assumes.
const FRAMERATE: u32 = 30;

/// Candidate H.264 encoders in preference order, hardware first.
const VIDEO_ENCODERS: &[&str] = &["vah264lpenc", "vah264enc", "x264enc", "openh264enc"];
const AUDIO_ENCODERS: &[&str] = &["fdkaacenc", "avenc_aac", "voaacenc"];

/// Set a property from its string form, skipping it if this encoder does not
/// have it. Encoders disagree about which knobs exist and about their exact
/// GObject types (enum vs. flags vs. uint), and `set_property_from_str` parses
/// all of them — so one spelling works everywhere and an unknown property
/// degrades to "leave it at the default" instead of aborting the recording.
fn set_arg(element: &gst::Element, name: &str, value: &str) {
    if element.has_property(name, None) {
        element.set_property_from_str(name, value);
    }
}

/// The first encoder present in the GStreamer registry, configured for *live*
/// capture. Defaults are tuned for file transcoding and misbehave here: plain
/// `x264enc` buffers whole seconds of lookahead (stalling the pipeline), and
/// `openh264enc` defaults to 128 kbit/s video. A stalled or starved branch
/// backs up into the sources and audibly crackles the audio.
fn video_encoder(bitrate_kbps: u32) -> Result<gst::Element> {
    for name in VIDEO_ENCODERS {
        let Ok(encoder) = gst::ElementFactory::make(name).build() else {
            continue;
        };
        match *name {
            // openh264 counts bitrate in bit/s; every other encoder here
            // counts it in kbit/s.
            "openh264enc" => {
                set_arg(&encoder, "rate-control", "bitrate");
                set_arg(&encoder, "bitrate", &(bitrate_kbps * 1000).to_string());
            }
            _ => {
                // zerolatency stops x264 buffering frames it waits to see;
                // the VA-API encoders ignore both properties under CQP rate
                // control, so setting them is safe everywhere.
                set_arg(&encoder, "tune", "zerolatency");
                set_arg(&encoder, "speed-preset", "veryfast");
                set_arg(&encoder, "bitrate", &bitrate_kbps.to_string());
            }
        }
        // A keyframe every ~4 s at 30 fps: seekable, and survives truncation.
        set_arg(&encoder, "key-int-max", "120");
        return Ok(encoder);
    }
    bail!(
        "no H.264 encoder found in the GStreamer registry — install one of: {}",
        VIDEO_ENCODERS.join(", ")
    )
}

fn audio_encoder() -> Result<gst::Element> {
    for name in AUDIO_ENCODERS {
        if let Ok(encoder) = gst::ElementFactory::make(name).build() {
            set_arg(&encoder, "bitrate", "192000");
            return Ok(encoder);
        }
    }
    bail!(
        "no AAC encoder found in the GStreamer registry — install one of: {}",
        AUDIO_ENCODERS.join(", ")
    )
}

/// Video bitrate for an output of this size, in kbit/s.
///
/// A flat 8 Mbit/s is about right for 1080p, thin for 4K and wasteful for
/// 720p, so scale with pixel count around that anchor and clamp the ends.
fn bitrate_for(width: u32, height: u32) -> u32 {
    const ANCHOR_PIXELS: f64 = 1920.0 * 1080.0;
    const ANCHOR_KBPS: f64 = 8000.0;
    let pixels = f64::from(width.max(1)) * f64::from(height.max(1));
    ((pixels / ANCHOR_PIXELS).sqrt() * ANCHOR_KBPS).round().clamp(2000.0, 40000.0) as u32
}

/// Which encoders and plugins this machine actually has. Used by `--check`.
pub fn registry_report() -> String {
    let _ = gst::init();
    let present = |name: &str| {
        if gst::ElementFactory::find(name).is_some() {
            "present"
        } else {
            "MISSING"
        }
    };
    let mut out = String::from("GStreamer elements:\n");
    for name in ["pipewiresrc", "pulsesrc", "videocrop", "videoconvert", "videoscale",
                 "valve", "mp4mux", "h264parse", "aacparse", "audiomixer", "filesink"] {
        out += &format!("  {name:<14} {}\n", present(name));
    }
    out += "H.264 encoders (first present one is used):\n";
    for name in VIDEO_ENCODERS {
        out += &format!("  {name:<14} {}\n", present(name));
    }
    out += "AAC encoders (first present one is used):\n";
    for name in AUDIO_ENCODERS {
        out += &format!("  {name:<14} {}\n", present(name));
    }
    out += "Audio inputs:\n";
    for device in list_devices(false) {
        out += &format!("  {}{}\n", device.label, if device.is_default { "  (default)" } else { "" });
    }
    out += "Audio outputs (system audio):\n";
    for device in list_devices(true) {
        out += &format!("  {}{}\n", device.label, if device.is_default { "  (default)" } else { "" });
    }
    out
}

// ── portal ───────────────────────────────────────────────────────────────

/// The size of the stream the portal granted, in pixels.
pub type StreamSize = (u32, u32);

/// A granted screencast: the PipeWire stream, plus the portal objects that
/// must stay alive for as long as it is being read.
///
/// Keeping these alive is not optional. `ashpd::desktop::Session` has no
/// `Drop` impl and ashpd caches its D-Bus connection in a process-wide
/// `OnceLock`, so dropping the handles closes nothing — the compositor keeps
/// the session and its PipeWire stream running until the process exits. The
/// previous code dropped both immediately and leaked one live capture per
/// recording. [`PortalStream::close`] is the counterpart.
pub struct PortalStream {
    pub node_id: u32,
    pub size: StreamSize,
    /// The output's origin in the compositor's global coordinate space.
    /// `(0, 0)` on a single-monitor desktop.
    pub position: (i32, i32),
    fd: OwnedFd,
    proxy: Screencast<'static>,
    session: ashpd::desktop::Session<'static, Screencast<'static>>,
}

impl PortalStream {
    /// End the screencast session. Best-effort: the recording is already over
    /// by the time this runs, and a failure here only means the compositor
    /// cleans up when we exit instead of now — but it is worth saying so,
    /// because silently leaking sessions is exactly the bug this replaced.
    pub async fn close(self) {
        if let Err(e) = self.session.close().await {
            eprintln!("cosmic-recorder: could not close the screencast session: {e}");
        }
        drop(self.proxy);
        drop(self.fd);
    }
}

/// Ask the portal for a monitor stream, reusing the saved restore token so the
/// permission dialog only ever shows once.
///
/// **This is the call that can put a dialog on screen.** Do it before any
/// countdown, not inside the recording.
pub async fn open_portal_stream() -> Result<PortalStream> {
    let restore_token = fs::read_to_string(token_path()).ok();

    let proxy = Screencast::new().await?;
    let session = proxy.create_session().await?;
    proxy
        .select_sources(
            &session,
            CursorMode::Embedded,
            SourceType::Monitor.into(),
            false,
            restore_token.as_deref(),
            PersistMode::ExplicitlyRevoked,
        )
        .await?;

    let response = proxy.start(&session, None).await?.response()?;

    if let Some(token) = response.restore_token() {
        let path = token_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, token)?;
    }

    let stream = response
        .streams()
        .first()
        .context("portal returned no stream")?;
    let (w, h) = stream.size().context("portal did not report stream size")?;
    let node_id = stream.pipe_wire_node_id();
    let position = stream.position().unwrap_or((0, 0));
    let fd = proxy.open_pipe_wire_remote(&session).await?;

    Ok(PortalStream {
        node_id,
        size: (w as u32, h as u32),
        position,
        fd,
        proxy,
        session,
    })
}

// ── pipeline ─────────────────────────────────────────────────────────────

/// Pause offset in nanoseconds, shared between the control handler (which
/// accumulates it) and the pad probes (which subtract it).
type PauseOffset = Arc<AtomicU64>;

/// The live pipeline plus the handles needed to steer it mid-recording.
struct Recording {
    pipeline: gst::Pipeline,
    output: PathBuf,
    /// `pulsesrc` for the microphone, when there is one — for live mute.
    mic: Option<gst::Element>,
    /// One per muxer-bound branch; closed while paused.
    valves: Vec<gst::Element>,
    pause_offset: PauseOffset,
    /// When the current pause began, in pipeline running time.
    paused_since: Option<gst::ClockTime>,
    /// Video frames that have reached the encoder.
    ///
    /// The compositor can grant a stream and then never send a frame — and
    /// when that happens nothing errors: `mp4mux` simply receives EOS on a
    /// video pad that never got caps, writes an empty file, and the recording
    /// reports success. Counting frames is what turns that silent 0-byte
    /// "Saved" into a real failure.
    frames: Arc<AtomicU64>,
}

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().with_context(|| {
        format!("GStreamer element {factory:?} is missing — install the plugin that provides it")
    })
}

/// A queue sized for a live branch.
///
/// A muxer waits for whichever branch is behind, which back-pressures the
/// other branch's *source*. Sources are live and can't wait: pulsesrc
/// overruns its ring buffer and drops samples (audible crackle), and
/// pipewiresrc drops frames. These queues give the branches room to absorb
/// encoder hiccups instead.
fn queue(buffers: u32, time_ns: u64) -> Result<gst::Element> {
    let queue = make("queue")?;
    queue.set_property("max-size-buffers", buffers);
    queue.set_property("max-size-bytes", 0u32);
    queue.set_property("max-size-time", time_ns);
    Ok(queue)
}

/// Insert a valve, and a probe on its output that shifts timestamps back by
/// the accumulated pause duration.
///
/// This is what makes pause correct on a *live* pipeline. Setting the whole
/// pipeline to `Paused` — the obvious approach, and what this used to do —
/// does not stop live sources producing, and leaves the clock running, so the
/// muxer ends up with a hole the size of the pause: a frozen frame and audio
/// displaced by the same amount. Dropping buffers and closing the timeline up
/// afterwards gives a file with no gap at all.
/// `counter`, when given, is incremented per buffer — used to notice a stream
/// that is granted but never delivers frames.
fn valve_with_offset(offset: &PauseOffset, counter: Option<Arc<AtomicU64>>) -> Result<gst::Element> {
    let valve = make("valve")?;
    valve.set_property("drop", false);
    let src = valve.static_pad("src").context("valve has no src pad")?;
    let offset = offset.clone();
    src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let shift = gst::ClockTime::from_nseconds(offset.load(Ordering::Relaxed));
        if let Some(buffer) = info.buffer_mut() {
            let buffer = buffer.make_mut();
            if let Some(pts) = buffer.pts() {
                buffer.set_pts(pts.saturating_sub(shift));
            }
            if let Some(dts) = buffer.dts() {
                buffer.set_dts(dts.saturating_sub(shift));
            }
            if let Some(counter) = &counter {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(valve)
}

/// Link a chain of elements that have always-available static pads.
fn link(elements: &[&gst::Element]) -> Result<()> {
    for pair in elements.windows(2) {
        pair[0].link(pair[1]).with_context(|| {
            format!(
                "cannot link {} to {} — the two elements have no compatible format",
                pair[0].name(),
                pair[1].name()
            )
        })?;
    }
    Ok(())
}

/// Link `tail` into a request pad of `mux`.
///
/// `template` must be the right one for the stream: mp4mux offers both
/// `video_%u` and `audio_%u`, and it will happily hand out a video pad for an
/// audio stream if asked.
fn link_to_mux(tail: &gst::Element, mux: &gst::Element, template: &str) -> Result<()> {
    let src = tail.static_pad("src").context("no src pad to mux")?;
    let sink = mux
        .request_pad_simple(template)
        .with_context(|| format!("mp4mux refused a new {template} pad"))?;
    src.link(&sink)
        .context("cannot link an encoded stream into mp4mux")?;
    Ok(())
}

fn build(config: &Config, stream: &PortalStream) -> Result<Recording> {
    let output = output_path(config.save_dir.as_ref())?;
    let pause_offset: PauseOffset = Arc::new(AtomicU64::new(0));
    let pipeline = gst::Pipeline::new();

    // ── video ────────────────────────────────────────────────────────────
    let source = make("pipewiresrc")?;
    source.set_property("fd", stream.fd.as_raw_fd());
    source.set_property("path", stream.node_id.to_string());
    // PipeWire buffers arrive without usable timestamps; stamping them with
    // the pipeline running time is what keeps audio and video in sync.
    source.set_property("do-timestamp", true);

    // Raw 1080p is ~8 MB a frame, so cap the video queue by buffer count.
    let src_queue = queue(5, 0)?;

    // Force a constant framerate. This is not a quality tweak — without it a
    // recording is *shorter than the time it ran for*.
    //
    // The compositor only sends a frame when something on screen changes, so
    // an idle desktop produces far fewer than the negotiated rate. Those
    // buffers still come out evenly spaced at the caps framerate, so idle time
    // is silently compressed out of the timeline: measured here, 60 s of
    // recording a mostly-static screen yielded a 25.8 s file.
    //
    // `videorate` fixes it by duplicating the last frame to fill the gaps (and
    // dropping surplus frames when the screen is busy), so one second of
    // wall time is always one second of video. Duplicated frames cost almost
    // nothing: H.264 encodes them as near-empty P-frames.
    let rate = make("videorate")?;
    let rate_caps = make("capsfilter")?;
    rate_caps.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(FRAMERATE as i32, 1))
            .build(),
    );

    let convert = make("videoconvert")?;
    convert.set_property("n-threads", 0u32);

    let mut video: Vec<gst::Element> = vec![source, src_queue, rate, rate_caps, convert];

    let mut sized = stream.size;
    if let Some(region) = config.region {
        // Region coordinates and stream pixels both start at the granted
        // output's top-left, so no offset is needed — as long as they are the
        // *same* output. A non-zero origin means the compositor granted a
        // secondary output, which is the case the region overlay cannot
        // currently account for. Say so rather than silently cropping the
        // wrong pixels. See docs/known-issues.md issue 1.
        if stream.position != (0, 0) {
            eprintln!(
                "cosmic-recorder: recording a region of an output at {:?}; if the selection was \
                 drawn on a different monitor the crop will be wrong",
                stream.position
            );
        }
        let region = match config.region_reference {
            Some(reference) if reference != stream.size => region.scaled(reference, stream.size),
            _ => region,
        };
        let (l, r, t, b) = region.crop_values(stream.size.0, stream.size.1);
        let crop = make("videocrop")?;
        // videocrop takes insets, not a rectangle.
        crop.set_property("left", l as i32);
        crop.set_property("right", r as i32);
        crop.set_property("top", t as i32);
        crop.set_property("bottom", b as i32);
        sized = (stream.size.0 - l - r, stream.size.1 - t - b);
        video.push(crop);
    }

    if let Some(max) = config.quality.max_height().filter(|max| sized.1 > *max) {
        let width = (sized.0 * max / sized.1.max(1)) & !1;
        let scale = make("videoscale")?;
        // videoscale alone does nothing: it needs a downstream caps filter
        // stating the target size.
        let caps = make("capsfilter")?;
        caps.set_property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", width as i32)
                .field("height", max as i32)
                .build(),
        );
        sized = (width, max);
        video.push(scale);
        video.push(caps);
    }

    let frames = Arc::new(AtomicU64::new(0));
    let video_valve = valve_with_offset(&pause_offset, Some(frames.clone()))?;
    let encoder = video_encoder(bitrate_for(sized.0, sized.1))?;
    let parse = make("h264parse")?;
    let mux_queue = queue(0, 2_000_000_000)?;
    video.extend([video_valve.clone(), encoder, parse, mux_queue]);

    // ── muxer and sink ───────────────────────────────────────────────────
    let mux = make("mp4mux")?;
    let sink = make("filesink")?;
    // Passed as a typed value — no quoting, so a path with spaces is fine.
    sink.set_property("location", output.to_string_lossy().as_ref());

    let mut all: Vec<gst::Element> = video.clone();
    all.push(mux.clone());
    all.push(sink.clone());

    // ── audio ────────────────────────────────────────────────────────────
    let mut valves = vec![video_valve];
    let mut mic_source = None;
    let mut audio_tail: Option<gst::Element> = None;

    if config.mix != SoundMix::None {
        let mut sources = Vec::new();
        if matches!(config.mix, SoundMix::Mic | SoundMix::MicAndSystem) {
            let device = match &config.mic_device {
                Some(device) => device.clone(),
                None => default_device(false)?,
            };
            let source = audio_source(&device)?;
            mic_source = Some(source[0].clone());
            sources.push(source);
        }
        if matches!(config.mix, SoundMix::System | SoundMix::MicAndSystem) {
            let device = match &config.system_device {
                Some(device) => device.clone(),
                None => default_device(true)?,
            };
            sources.push(audio_source(&device)?);
        }

        // Two sources are blended through audiomixer, which resamples and
        // time-aligns its inputs (unlike `adder`, which just sums samples and
        // needs identical formats — which two devices will not have).
        let merged = if sources.len() > 1 {
            let mixer = make("audiomixer")?;
            all.push(mixer.clone());
            for chain in &sources {
                all.extend(chain.iter().cloned());
            }
            Some(mixer)
        } else {
            all.extend(sources[0].iter().cloned());
            None
        };

        let audio_valve = valve_with_offset(&pause_offset, None)?;
        let encoder = audio_encoder()?;
        let parse = make("aacparse")?;
        let queue_out = queue(0, 2_000_000_000)?;
        let tail = [audio_valve.clone(), encoder, parse, queue_out];
        all.extend(tail.iter().cloned());
        valves.push(audio_valve);

        for element in &all {
            if element.parent().is_none() {
                pipeline.add(element)?;
            }
        }

        for chain in &sources {
            let refs: Vec<&gst::Element> = chain.iter().collect();
            link(&refs)?;
        }
        match &merged {
            Some(mixer) => {
                for chain in &sources {
                    let last = chain.last().expect("audio chain is never empty");
                    let src = last.static_pad("src").context("no src pad to mixer")?;
                    let sink = mixer
                        .request_pad_simple("sink_%u")
                        .context("audiomixer refused a new input pad")?;
                    src.link(&sink).context("cannot link into audiomixer")?;
                }
                mixer.link(&tail[0])?;
            }
            None => {
                let last = sources[0].last().expect("audio chain is never empty");
                last.link(&tail[0])?;
            }
        }
        let refs: Vec<&gst::Element> = tail.iter().collect();
        link(&refs)?;
        audio_tail = Some(tail.last().expect("audio tail is never empty").clone());
    } else {
        for element in &all {
            if element.parent().is_none() {
                pipeline.add(element)?;
            }
        }
    }

    // ── wire it up ───────────────────────────────────────────────────────
    let video_refs: Vec<&gst::Element> = video.iter().collect();
    link(&video_refs)?;
    link_to_mux(
        video.last().expect("video chain is never empty"),
        &mux,
        "video_%u",
    )?;
    if let Some(tail) = &audio_tail {
        link_to_mux(tail, &mux, "audio_%u")?;
    }
    mux.link(&sink)
        .context("cannot link mp4mux to the output file")?;

    Ok(Recording {
        pipeline,
        output,
        mic: mic_source,
        valves,
        pause_offset,
        paused_since: None,
        frames,
    })
}

/// `pulsesrc → queue → audioconvert → audioresample`, as a linkable chain.
fn audio_source(device: &str) -> Result<Vec<gst::Element>> {
    let source = make("pulsesrc")?;
    // Passed as a typed value, so device names are never re-parsed.
    source.set_property("device", device);
    // 2 s of slack against scheduling jitter.
    source.set_property("buffer-time", 2_000_000i64);
    Ok(vec![
        source,
        // Raw audio is cheap, so cap this one by time rather than count.
        queue(0, 2_000_000_000)?,
        make("audioconvert")?,
        make("audioresample")?,
    ])
}

// ── running ──────────────────────────────────────────────────────────────

/// Run one recording to completion against an already-granted portal stream.
///
/// Sends the output path on `started` once the pipeline is playing; finalizes
/// and returns that path when `stop` fires (or its sender is dropped).
/// Mid-recording commands arrive on `control`.
pub async fn record(
    config: Config,
    stream: PortalStream,
    started: oneshot::Sender<PathBuf>,
    stop: oneshot::Receiver<()>,
    control: mpsc::UnboundedReceiver<Control>,
) -> Result<PathBuf> {
    gst::init()?;

    let mut recording = match build(&config, &stream) {
        Ok(recording) => recording,
        Err(e) => {
            stream.close().await;
            return Err(e);
        }
    };

    if let Err(e) = recording
        .pipeline
        .set_state(gst::State::Playing)
        .context("failed to start the pipeline")
    {
        let _ = recording.pipeline.set_state(gst::State::Null);
        stream.close().await;
        return Err(e);
    }
    let _ = started.send(recording.output.clone());

    let result = run_until_stopped(&mut recording, stop, control).await;
    let _ = recording.pipeline.set_state(gst::State::Null);
    // The compositor keeps capturing until the session is closed, so this must
    // happen on every path out, not just the happy one.
    stream.close().await;

    if let Err(e) = result {
        // Without a clean EOS the mp4 has no header and cannot play —
        // don't leave the corpse in the save folder.
        let _ = fs::remove_file(&recording.output);
        return Err(e);
    }

    // EOS completing is not proof of a usable file. `mp4mux` buffers the whole
    // recording and writes at EOS, so if a branch never produced data it emits
    // an empty file and reports success. Never hand back a file that cannot
    // play — a truthful error beats a "Saved" that lies.
    let written = fs::metadata(&recording.output).map(|m| m.len()).unwrap_or(0);
    if written < MIN_USABLE_OUTPUT {
        let _ = fs::remove_file(&recording.output);
        bail!(
            "the recording finished but produced only {written} bytes — no usable video was \
             captured, so nothing was saved"
        );
    }
    Ok(recording.output)
}

fn apply_control(recording: &mut Recording, command: Control) {
    match command {
        Control::SetMicMuted(muted) => {
            if let Some(mic) = &recording.mic {
                mic.set_property("mute", muted);
            }
        }
        Control::SetPaused(true) => {
            if recording.paused_since.is_none() {
                recording.paused_since = recording.pipeline.current_running_time();
                for valve in &recording.valves {
                    valve.set_property("drop", true);
                }
            }
        }
        Control::SetPaused(false) => {
            if let Some(since) = recording.paused_since.take() {
                // Everything downstream is shifted back by the time spent
                // paused, so the recorded timeline has no gap.
                let now = recording
                    .pipeline
                    .current_running_time()
                    .unwrap_or(gst::ClockTime::ZERO);
                let elapsed = now.saturating_sub(since);
                recording
                    .pause_offset
                    .fetch_add(elapsed.nseconds(), Ordering::Relaxed);
            }
            for valve in &recording.valves {
                valve.set_property("drop", false);
            }
        }
        // Handled by the caller before reaching here.
        Control::Abort => {}
    }
}

/// Wait for a stop request while watching the bus, so a mid-recording failure
/// (encoder error, audio device vanishing) surfaces immediately instead of
/// silently producing a broken file. On stop, finalize via EOS — mp4mux only
/// writes the file header on EOS; skip it and the file is dead.
async fn run_until_stopped(
    recording: &mut Recording,
    mut stop: oneshot::Receiver<()>,
    mut control: mpsc::UnboundedReceiver<Control>,
) -> Result<()> {
    use futures_util::StreamExt;
    use gst::MessageView;

    let describe =
        |e: &gst::message::Error| anyhow::anyhow!("{} ({})", e.error(), e.debug().unwrap_or_default());

    let bus = recording.pipeline.bus().expect("pipeline has no bus");
    let mut messages = bus.stream_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]);

    // The compositor can accept the session and then send nothing at all.
    // GStreamer does not treat that as an error — the muxer simply waits — so
    // without this check the user records for a minute, we report "Saved", and
    // the file is zero bytes. Fail early and say what to do about it.
    let frame_deadline = tokio::time::sleep(NO_FRAME_TIMEOUT);
    tokio::pin!(frame_deadline);
    let mut frames_checked = false;

    loop {
        tokio::select! {
            // Sender dropped counts as a stop request too.
            _ = &mut stop => break,
            _ = &mut frame_deadline, if !frames_checked => {
                frames_checked = true;
                if recording.frames.load(Ordering::Relaxed) == 0 {
                    bail!(
                        "the screen-capture stream was granted but delivered no frames in {}s — \
                         nothing was recorded. Try again; if it persists, reset the screen-share \
                         permission with: rm ~/.config/cosmic-recorder/restore-token",
                        NO_FRAME_TIMEOUT.as_secs()
                    );
                }
            }
            Some(command) = control.recv() => {
                if matches!(command, Control::Abort) {
                    bail!("recording aborted");
                }
                apply_control(recording, command);
            }
            msg = messages.next() => {
                if let Some(msg) = msg
                    && let MessageView::Error(e) = msg.view()
                {
                    bail!("recording failed: {}", describe(e));
                }
                bail!("pipeline stopped unexpectedly");
            }
        }
    }

    // A closed valve would swallow the last buffers; reopen before finalizing.
    apply_control(recording, Control::SetPaused(false));

    recording.pipeline.send_event(gst::event::Eos::new());
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            tokio::select! {
                // Force-stop can still land while the file is finalizing.
                Some(command) = control.recv() => {
                    if matches!(command, Control::Abort) {
                        bail!("recording aborted");
                    }
                }
                msg = messages.next() => {
                    let Some(msg) = msg else {
                        bail!("bus closed before EOS");
                    };
                    match msg.view() {
                        MessageView::Eos(_) => return Ok(()),
                        MessageView::Error(e) => bail!("while finalizing: {}", describe(e)),
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .context("timed out waiting for EOS")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_parses() {
        let r = Region::parse("100,200,1280x720").unwrap();
        assert_eq!(
            r,
            Region {
                x: 100,
                y: 200,
                width: 1280,
                height: 720
            }
        );
        assert!(Region::parse("nonsense").is_err());
    }

    #[test]
    fn scaling_maps_logical_to_physical() {
        // 2x HiDPI: 1920x1080 logical overlay, 3840x2160 physical stream.
        let r = Region {
            x: 100,
            y: 50,
            width: 640,
            height: 360,
        };
        let scaled = r.scaled((1920, 1080), (3840, 2160));
        assert_eq!(
            scaled,
            Region {
                x: 200,
                y: 100,
                width: 1280,
                height: 720
            }
        );
        // Identity when spaces match.
        assert_eq!(r.scaled((1920, 1080), (1920, 1080)), r);
    }

    #[test]
    fn crop_is_clamped_and_even() {
        let r = Region {
            x: 10,
            y: 20,
            width: 301,
            height: 199,
        };
        let (l, rr, t, b) = r.crop_values(1920, 1080);
        assert_eq!((l, t), (10, 20));
        assert_eq!((1920 - l - rr) % 2, 0);
        assert_eq!((1080 - t - b) % 2, 0);

        // Region larger than the stream must not underflow.
        let big = Region {
            x: 0,
            y: 0,
            width: 4000,
            height: 4000,
        };
        assert_eq!(big.crop_values(1920, 1080), (0, 0, 0, 0));
    }

    #[test]
    fn crop_survives_a_degenerate_stream() {
        // `clamp(2, stream_w - x)` panics when the frame is under 2px wide.
        let r = Region {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(r.crop_values(1, 1), (0, 0, 0, 0));
        assert_eq!(r.crop_values(0, 0), (0, 0, 0, 0));
    }

    #[test]
    fn bitrate_scales_with_resolution() {
        assert_eq!(bitrate_for(1920, 1080), 8000);
        assert!(bitrate_for(3840, 2160) > bitrate_for(1920, 1080));
        assert!(bitrate_for(1280, 720) < bitrate_for(1920, 1080));
        // Clamped at both ends rather than trailing off to nothing.
        assert!(bitrate_for(1, 1) >= 2000);
        assert!(bitrate_for(15360, 8640) <= 40000);
    }
}
