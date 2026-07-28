//! Recording engine: portal negotiation + GStreamer pipeline.
//!
//! Two phases on purpose: [`open_portal_stream`] can show COSMIC's permission
//! dialog, so callers do it *before* any countdown; [`record`] then runs the
//! pipeline. Built element by element, not via `gst::parse::launch` — that
//! parser splits on whitespace, so a save folder with a space in it failed.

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

    /// Crop insets (left, right, top, bottom), clamped and rounded even for
    /// H.264. Rounding only shrinks, so the on-screen border stays out of shot.
    fn crop_values(&self, stream_w: u32, stream_h: u32) -> (u32, u32, u32, u32) {
        // clamp() below panics on min > max.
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

/// Capture devices from GStreamer's registry; `monitors` picks sink monitors
/// (system audio) over mics. `node.name` is exactly the pulse device string.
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

/// Creates the directory too: otherwise filesink fails opaquely at Playing.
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

/// Generous: videorate needs a second frame before it emits the first.
const NO_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Smaller than any real mp4 (ftyp + moov + mdat + a frame).
const MIN_USABLE_OUTPUT: u64 = 1024;

/// What videorate normalises the variable capture rate to. Also what
/// `key-int-max=120` assumes (a keyframe every ~4 s).
const FRAMERATE: u32 = 30;

/// Candidate H.264 encoders in preference order, hardware first.
const VIDEO_ENCODERS: &[&str] = &["vah264lpenc", "vah264enc", "x264enc", "openh264enc"];
const AUDIO_ENCODERS: &[&str] = &["fdkaacenc", "avenc_aac", "voaacenc"];

/// Encoders disagree on which properties exist and their GObject types;
/// string form parses them all, and an absent one is skipped.
fn set_arg(element: &gst::Element, name: &str, value: &str) {
    if element.has_property(name, None) {
        element.set_property_from_str(name, value);
    }
}

/// First encoder in the registry, tuned for *live* capture — the defaults are
/// for transcoding and stall or starve the pipeline, which crackles the audio.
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

/// kbit/s, scaled around 8 Mbit/s at 1080p and clamped at both ends.
fn bitrate_for(width: u32, height: u32) -> u32 {
    const ANCHOR_PIXELS: f64 = 1920.0 * 1080.0;
    const ANCHOR_KBPS: f64 = 8000.0;
    let pixels = f64::from(width.max(1)) * f64::from(height.max(1));
    ((pixels / ANCHOR_PIXELS).sqrt() * ANCHOR_KBPS).round().clamp(2000.0, 40000.0) as u32
}

/// Used by `--check`.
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

/// A granted screencast, holding the portal objects alive.
///
/// Not optional: `Session` has no `Drop` impl and ashpd's D-Bus connection is
/// a process-wide `OnceLock`, so dropping these closes nothing and the
/// compositor keeps capturing. [`PortalStream::close`] is the counterpart.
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
    /// Best-effort, but noisy on failure: silently leaking sessions is the bug
    /// this replaced.
    pub async fn close(self) {
        if let Err(e) = self.session.close().await {
            eprintln!("cosmic-recorder: could not close the screencast session: {e}");
        }
        drop(self.proxy);
        drop(self.fd);
    }
}

/// Reuses the saved restore token so the dialog shows once. **This is the call
/// that can put a dialog on screen** — do it before any countdown.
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

/// Nanoseconds, accumulated on resume and subtracted by the pad probes.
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
    /// The compositor can grant a stream and never send a frame; nothing
    /// errors, mp4mux just writes an empty file. This catches that.
    frames: Arc<AtomicU64>,
}

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().with_context(|| {
        format!("GStreamer element {factory:?} is missing — install the plugin that provides it")
    })
}

/// The muxer waits for the slowest branch, which back-pressures the other
/// branch's source. Live sources can't wait — pulsesrc crackles, pipewiresrc
/// drops frames — so each branch needs slack.
fn queue(buffers: u32, time_ns: u64) -> Result<gst::Element> {
    let queue = make("queue")?;
    queue.set_property("max-size-buffers", buffers);
    queue.set_property("max-size-bytes", 0u32);
    queue.set_property("max-size-time", time_ns);
    Ok(queue)
}

/// A valve plus a probe that shifts timestamps back by the accumulated pause.
///
/// `set_state(Paused)` does not work on a *live* pipeline: sources keep
/// producing and the clock keeps running, so the file gets a hole the size of
/// the pause. Dropping buffers and closing the timeline up avoids that.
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

/// `template` matters: mp4mux will hand out a video pad for an audio stream.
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

    // Not a quality tweak: without this a recording is *shorter than the time
    // it ran for*. The compositor only sends frames on change, but they arrive
    // evenly spaced at the caps rate, so idle time gets compressed out — 60 s
    // measured as 25.8 s. videorate duplicates to fill the gaps.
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
        // Region coords and stream pixels both start at the granted output's
        // top-left, so no offset is needed — provided it is the *same* output.
        // Cropping the wrong display silently is worse than not recording.
        if let Some(reason) = crate::outputs::region_mismatch(
            &crate::outputs::all(),
            config.region_reference,
            stream.position,
        ) {
            bail!("{reason}. Redraw the region on the display you are recording.");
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
    // PipeWire's stream-restore module remembers volume and mute *per
    // application name*. Toggling the mic chip off once made it remember
    // "cosmic-recorder = muted", and every later recording then started muted
    // — silently, including runs that never touch the mute control. Setting it
    // explicitly each time overrides the remembered value.
    source.set_property("mute", false);
    source.set_property("volume", 1.0f64);
    Ok(vec![
        source,
        // Raw audio is cheap, so cap this one by time rather than count.
        queue(0, 2_000_000_000)?,
        make("audioconvert")?,
        make("audioresample")?,
    ])
}

// ── running ──────────────────────────────────────────────────────────────

/// Sends the path on `started` once playing; finalizes when `stop` fires.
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

    // The pulse stream does not exist until PLAYING is reached, and
    // stream-restore applies its remembered per-application mute at that
    // moment — overriding anything set at construction. Re-assert it here, or
    // one past use of the mic-mute chip silently mutes every later recording.
    if let Some(mic) = recording.mic.clone() {
        let pipeline = recording.pipeline.clone();
        tokio::task::spawn_blocking(move || {
            let _ = pipeline.state(gst::ClockTime::from_seconds(5));
            mic.set_property("mute", false);
        })
        .await
        .ok();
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

    // EOS completing is not proof of a usable file: mp4mux writes an empty one
    // if a branch never produced data.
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

/// Watches the bus so a mid-recording failure surfaces instead of silently
/// producing a broken file. Finalizes via EOS — mp4mux needs it for the header.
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

    // GStreamer never errors on a stream that delivers nothing; the muxer just
    // waits, and we would report "Saved" for a zero-byte file.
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
