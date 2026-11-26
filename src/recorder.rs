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

/// Encoding effort and visual-quality target, independent of resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum RecordingProfile {
    Balanced,
    #[default]
    High,
    Maximum,
}

impl RecordingProfile {
    fn target_usage(self) -> u32 {
        match self {
            Self::Balanced => 4,
            Self::High => 2,
            Self::Maximum => 1,
        }
    }

    fn max_qp(self) -> u32 {
        match self {
            Self::Balanced => 30,
            Self::High => 24,
            Self::Maximum => 20,
        }
    }

    /// Per-frame quantizer for VA encoders that offer nothing but constant
    /// QP. `max_qp` does not apply in that mode — these values are the only
    /// quality control the driver exposes.
    fn va_qp(self) -> u32 {
        match self {
            Self::Balanced => 26,
            Self::High => 22,
            Self::Maximum => 18,
        }
    }

    /// AAC bitrate in bit/s. Screen recordings carry speech and UI sound
    /// rather than music, so these sit below what a music encoder would want.
    fn aac_bitrate(self) -> u32 {
        match self {
            Self::Balanced => 128_000,
            Self::High => 192_000,
            Self::Maximum => 256_000,
        }
    }

    /// `audioresample` filter quality, 0-10. Only does work when the source is
    /// not already at 48 kHz, so the higher settings are close to free.
    fn resample_quality(self) -> u32 {
        match self {
            Self::Balanced => 4,
            Self::High => 8,
            Self::Maximum => 10,
        }
    }

    fn x264_quantizer(self) -> u32 {
        match self {
            Self::Balanced => 23,
            Self::High => 20,
            Self::Maximum => 17,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::High => "high",
            Self::Maximum => "maximum",
        }
    }
}

/// Constant output frame rate. The compositor may deliver fewer or more
/// frames; `videorate` duplicates or drops to match this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum FrameRate {
    Fps30,
    #[default]
    Fps60,
}

impl FrameRate {
    pub fn value(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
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
        Some(if monitors {
            "Audio/Sink"
        } else {
            "Audio/Source"
        }),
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
    pub profile: RecordingProfile,
    pub framerate: FrameRate,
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

const FINALIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Smaller than any real mp4 (ftyp + moov + mdat + a frame).
const MIN_USABLE_OUTPUT: u64 = 1024;

/// Candidate H.264 encoders, **hardware first**. Software encoding competes
/// for CPU with whatever is being recorded, so x264 is a fallback rather than
/// a quality preference; OpenH264 ships with `plugins-bad` and is the floor.
///
/// `vaapih264enc` matters more than its age suggests: on Intel machines where
/// the newer `va` plugin only provides the low-power encoder, it is the only
/// one offering a real bitrate mode.
const VIDEO_ENCODERS: &[&str] = &[
    "vah264enc",
    "vaapih264enc",
    "vah264lpenc",
    "nvh264enc",
    "qsvh264enc",
    "x264enc",
    "openh264enc",
];
/// Balanced prefers the low-power engine: less GPU time, slightly softer output.
const BALANCED_VIDEO_ENCODERS: &[&str] = &[
    "vah264lpenc",
    "vaapih264enc",
    "vah264enc",
    "nvh264enc",
    "qsvh264enc",
    "x264enc",
    "openh264enc",
];
const AUDIO_ENCODERS: &[&str] = &["fdkaacenc", "avenc_aac", "voaacenc"];

fn encoder_order(profile: RecordingProfile) -> &'static [&'static str] {
    match profile {
        RecordingProfile::Balanced => BALANCED_VIDEO_ENCODERS,
        RecordingProfile::High | RecordingProfile::Maximum => VIDEO_ENCODERS,
    }
}

/// Sets a property from its string form. Returns whether it took.
///
/// Encoders disagree on which properties exist *and* on which values their
/// enums accept: `vah264lpenc` exposes `rate-control` but offers only `cqp`
/// on Intel low-power hardware. `set_property_from_str` **panics** on a value
/// it cannot parse, which would kill the recorder as a recording starts, so
/// the value is checked against the property's own type first.
#[must_use = "a property that did not apply usually needs a fallback"]
fn set_arg(element: &gst::Element, name: &str, value: &str) -> bool {
    let Some(pspec) = element.find_property(name) else {
        return false;
    };
    let Ok(parsed) = gst::glib::Value::deserialize(value, pspec.value_type()) else {
        return false;
    };
    element.set_property_from_value(name, &parsed);
    true
}

/// `set_arg` where there is nothing to fall back to.
fn try_arg(element: &gst::Element, name: &str, value: &str) {
    let _ = set_arg(element, name, value);
}

/// The H.264 profile the pipeline prefers: High keeps CABAC and 8x8 transforms
/// available instead of a fallback to constrained-baseline.
fn high_profile_caps() -> gst::Caps {
    gst::Caps::builder("video/x-h264")
        .field("profile", "high")
        .build()
}

/// Whether this encoder can actually produce High Profile.
///
/// Asking for it downstream of one that cannot is a **negotiation failure**,
/// not a quiet downgrade — the recording would not start at all. Every encoder
/// in the ladder advertises High on this machine, but the fallback chain exists
/// precisely because other machines differ, so the request is only made where
/// the factory says it is possible.
fn advertises_high_profile(name: &str) -> bool {
    let Some(factory) = gst::ElementFactory::find(name) else {
        return false;
    };
    let wanted = high_profile_caps();
    factory.static_pad_templates().iter().any(|template| {
        template.direction() == gst::PadDirection::Src && template.caps().can_intersect(&wanted)
    })
}

/// First usable encoder in the profile's preference order, configured through
/// properties that actually belong to that implementation.
fn video_encoder(
    bitrate_kbps: u32,
    profile: RecordingProfile,
    framerate: u32,
) -> Result<(gst::Element, &'static str, String)> {
    for &name in encoder_order(profile) {
        let Ok(encoder) = gst::ElementFactory::make(name).build() else {
            continue;
        };
        match name {
            "openh264enc" => {
                try_arg(&encoder, "rate-control", "bitrate");
                try_arg(&encoder, "bitrate", &(bitrate_kbps * 1000).to_string());
                try_arg(&encoder, "max-bitrate", &(bitrate_kbps * 1000).to_string());
                try_arg(&encoder, "usage-type", "screen");
                try_arg(
                    &encoder,
                    "complexity",
                    if profile == RecordingProfile::Balanced {
                        "medium"
                    } else {
                        "high"
                    },
                );
                try_arg(&encoder, "qp-max", &profile.max_qp().to_string());
                try_arg(&encoder, "gop-size", &(framerate * 4).to_string());
                try_arg(&encoder, "enable-frame-skip", "false");
                // OpenH264 otherwise stays effectively single-threaded. Four
                // auto-sized slices roughly doubles throughput on 1080p60
                // without creating an excessive number of slice boundaries.
                let threads = std::thread::available_parallelism()
                    .map(|count| count.get().min(4))
                    .unwrap_or(1);
                try_arg(&encoder, "multi-thread", &threads.to_string());
                if threads > 1 {
                    try_arg(&encoder, "slice-mode", "auto");
                }
            }
            "x264enc" => {
                // Constant quality is a better promise for recordings than an
                // average bitrate that the encoder is free to undershoot.
                try_arg(&encoder, "pass", "qual");
                try_arg(&encoder, "quantizer", &profile.x264_quantizer().to_string());
                // No `bitrate` here: x264 ignores it under `pass=qual`.
                try_arg(&encoder, "tune", "zerolatency");
                try_arg(
                    &encoder,
                    "speed-preset",
                    match profile {
                        RecordingProfile::Balanced => "veryfast",
                        RecordingProfile::High => "faster",
                        RecordingProfile::Maximum => "fast",
                    },
                );
                try_arg(&encoder, "key-int-max", &(framerate * 4).to_string());
            }
            "vah264enc" | "vah264lpenc" | "vaapih264enc" => {
                // Constant QP, deliberately, even where the enum offers more.
                //
                // A `rate-control` value that sets cleanly is no evidence the
                // driver implements it. `vaapih264enc` advertises and accepts
                // cbr, vbr, icq and qvbr; on Intel UHD 620 every one of them
                // then fails at runtime, and only cqp encodes. The only way to
                // find that out is to fail a recording the user already
                // started, so the pipeline does not gamble.
                //
                // Constant quality suits screen capture anyway: there is no
                // bitrate budget to hit, only a picture to keep readable.
                try_arg(&encoder, "rate-control", "cqp");
                let qp = profile.va_qp();
                // The I-frame quantizer: `va` calls it qpi, `vaapi` init-qp.
                try_arg(&encoder, "qpi", &qp.to_string());
                try_arg(&encoder, "init-qp", &qp.to_string());
                // `va` sets P and B frames absolutely; `vaapi` as a delta.
                try_arg(&encoder, "qpp", &(qp + 2).to_string());
                try_arg(&encoder, "qpb", &(qp + 4).to_string());
                try_arg(&encoder, "qp-ip", "2");
                try_arg(&encoder, "qp-ib", "4");
                // Speed/quality balance and keyframe interval: the two plugins
                // spell both differently, so offer both names.
                try_arg(
                    &encoder,
                    "target-usage",
                    &profile.target_usage().to_string(),
                );
                try_arg(
                    &encoder,
                    "quality-level",
                    &profile.target_usage().to_string(),
                );
                try_arg(&encoder, "key-int-max", &(framerate * 4).to_string());
                try_arg(&encoder, "keyframe-period", &(framerate * 4).to_string());
                try_arg(&encoder, "cabac", "true");
                try_arg(&encoder, "dct8x8", "true");
                return Ok((encoder, name, format!("cqp qp={qp}")));
            }
            _ => {
                try_arg(&encoder, "bitrate", &bitrate_kbps.to_string());
                try_arg(&encoder, "key-int-max", &(framerate * 4).to_string());
                try_arg(&encoder, "gop-size", &(framerate * 4).to_string());
            }
        }
        return Ok((encoder, name, format!("{bitrate_kbps} kbit/s")));
    }
    bail!(
        "no H.264 encoder found in the GStreamer registry — install one of: {}",
        VIDEO_ENCODERS.join(", ")
    )
}

fn audio_encoder(profile: RecordingProfile) -> Result<gst::Element> {
    for name in AUDIO_ENCODERS {
        if let Ok(encoder) = gst::ElementFactory::make(name).build() {
            // Every AAC encoder here counts bitrate in bit/s.
            try_arg(&encoder, "bitrate", &profile.aac_bitrate().to_string());
            return Ok(encoder);
        }
    }
    bail!(
        "no AAC encoder found in the GStreamer registry — install one of: {}",
        AUDIO_ENCODERS.join(", ")
    )
}

/// kbit/s derived from pixels *per second*, so higher resolutions do not
/// silently receive fewer bits per pixel. Encoders using constant quality use
/// this as a maximum rather than a target.
fn bitrate_for(width: u32, height: u32, framerate: u32, profile: RecordingProfile) -> u32 {
    let (bits_per_pixel, min, max) = match profile {
        RecordingProfile::Balanced => (0.12, 2_000.0, 25_000.0),
        RecordingProfile::High => (0.13, 4_000.0, 60_000.0),
        RecordingProfile::Maximum => (0.18, 6_000.0, 80_000.0),
    };
    let pixels_per_second =
        f64::from(width.max(1)) * f64::from(height.max(1)) * f64::from(framerate.max(1));
    (pixels_per_second * bits_per_pixel / 1000.0)
        .round()
        .clamp(min, max) as u32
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
    for name in [
        "pipewiresrc",
        "pulsesrc",
        "videocrop",
        "videoconvert",
        "videorate",
        "videoscale",
        "capsfilter",
        "valve",
        "mp4mux",
        "h264parse",
        "aacparse",
        "audiomixer",
        "filesink",
    ] {
        out += &format!("  {name:<14} {}\n", present(name));
    }
    out += "H.264 encoders (High/Maximum preference order):\n";
    for name in VIDEO_ENCODERS {
        out += &format!("  {name:<14} {}\n", present(name));
    }
    let default_profile = RecordingProfile::default();
    let selected = encoder_order(default_profile)
        .iter()
        .find(|name| gst::ElementFactory::find(name).is_some())
        .copied()
        .unwrap_or("none");
    out += &format!(
        "Default video configuration:\n  profile={}; framerate={} fps; encoder={}\n",
        default_profile.label(),
        FrameRate::default().value(),
        selected,
    );
    out += "AAC encoders (first present one is used):\n";
    for name in AUDIO_ENCODERS {
        out += &format!("  {name:<14} {}\n", present(name));
    }
    out += "Audio inputs:\n";
    for device in list_devices(false) {
        out += &format!(
            "  {}{}\n",
            device.label,
            if device.is_default { "  (default)" } else { "" }
        );
    }
    out += "Audio outputs (system audio):\n";
    for device in list_devices(true) {
        out += &format!(
            "  {}{}\n",
            device.label,
            if device.is_default { "  (default)" } else { "" }
        );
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
    encoder_name: &'static str,
    video_size: (u32, u32),
    framerate: u32,
    /// How the rate is actually controlled — "cqp qp=22" or "16174 kbit/s".
    /// Not always a bitrate: VA encoders here run at constant quality.
    rate_summary: String,
    profile: RecordingProfile,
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
    /// `pipewiresrc`, to tell a lost capture apart from other pipeline errors.
    video_source: gst::Element,
    /// Where the video branch is ended. A dead `pipewiresrc` cannot forward
    /// EOS itself, so it is injected just downstream of it.
    video_entry: gst::Pad,
    audio_sources: Vec<gst::Element>,
}

/// A finished recording that was written to disk.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub path: PathBuf,
    /// The screen capture ended before the user stopped: the video freezes at
    /// that point, but everything captured up to it is in the file.
    pub capture_lost: bool,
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
fn valve_with_offset(
    offset: &PauseOffset,
    counter: Option<Arc<AtomicU64>>,
) -> Result<gst::Element> {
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
    let video_source = source.clone();
    let video_entry = src_queue
        .static_pad("sink")
        .context("queue has no sink pad")?;

    let framerate = config.framerate.value();

    // Not only a quality tweak: without this a recording is *shorter than the time
    // it ran for*. The compositor only sends frames on change, but they arrive
    // evenly spaced at the caps rate, so idle time gets compressed out — 60 s
    // measured as 25.8 s. videorate duplicates to fill the gaps.
    let rate = make("videorate")?;
    let rate_caps = make("capsfilter")?;
    rate_caps.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(framerate as i32, 1))
            .build(),
    );

    let convert = make("videoconvert")?;
    convert.set_property("n-threads", 0u32);

    // Normalise PipeWire's memory/colour format before videorate. In
    // particular, videorate cannot consume every DMABuf format a compositor
    // is allowed to negotiate.
    let mut video: Vec<gst::Element> = vec![source, src_queue, convert, rate, rate_caps];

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
        scale.set_property("n-threads", 0u32);
        match config.profile {
            RecordingProfile::Balanced => try_arg(&scale, "method", "bilinear"),
            RecordingProfile::High => {
                // No `sharpen`: videoscale applies it only in the lanczos/sinc
                // family, so with catrom it is silently inert.
                try_arg(&scale, "method", "catrom");
            }
            RecordingProfile::Maximum => {
                try_arg(&scale, "method", "lanczos");
                try_arg(&scale, "gamma-decode", "true");
                try_arg(&scale, "sharpen", "0.12");
            }
        }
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
    let bitrate_kbps = bitrate_for(sized.0, sized.1, framerate, config.profile);
    let (encoder, encoder_name, rate_summary) =
        video_encoder(bitrate_kbps, config.profile, framerate)?;
    let parse = make("h264parse")?;
    let mux_queue = queue(0, 2_000_000_000)?;
    video.extend([video_valve.clone(), encoder]);
    if advertises_high_profile(encoder_name) {
        let encoded_caps = make("capsfilter")?;
        encoded_caps.set_property("caps", high_profile_caps());
        video.push(encoded_caps);
    }
    video.extend([parse, mux_queue]);

    // ── muxer and sink ───────────────────────────────────────────────────
    let mux = make("mp4mux")?;
    // Without this the moov atom is written last, so a player has to read to
    // the end of the file before it can start or seek — painful for a
    // multi-gigabyte screen recording, and worse over a network share. The
    // cost is one rewrite pass through a temporary file when the recording
    // stops, which happens after the UI has already reported completion.
    try_arg(&mux, "faststart", "true");
    let sink = make("filesink")?;
    // Passed as a typed value — no quoting, so a path with spaces is fine.
    sink.set_property("location", output.to_string_lossy().as_ref());

    let mut all: Vec<gst::Element> = video.clone();
    all.push(mux.clone());
    all.push(sink.clone());

    // ── audio ────────────────────────────────────────────────────────────
    let mut valves = vec![video_valve];
    let mut mic_source = None;
    let mut audio_sources = Vec::new();
    let mut audio_tail: Option<gst::Element> = None;

    if config.mix != SoundMix::None {
        let mut sources = Vec::new();
        if matches!(config.mix, SoundMix::Mic | SoundMix::MicAndSystem) {
            let device = match &config.mic_device {
                Some(device) => device.clone(),
                None => default_device(false)?,
            };
            let source = audio_source(&device, config.profile)?;
            mic_source = Some(source[0].clone());
            sources.push(source);
        }
        if matches!(config.mix, SoundMix::System | SoundMix::MicAndSystem) {
            let device = match &config.system_device {
                Some(device) => device.clone(),
                None => default_device(true)?,
            };
            sources.push(audio_source(&device, config.profile)?);
        }
        audio_sources = sources.iter().map(|chain| chain[0].clone()).collect();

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
        // Pin the format again *after* the mixer. audiomixer negotiates its
        // output with whatever is downstream, and an AAC encoder will happily
        // take mono — so without this a mic-plus-system recording silently
        // downmixes to one channel even though both inputs are stereo.
        let mixed_caps = make("capsfilter")?;
        mixed_caps.set_property("caps", audio_caps());
        let encoder = audio_encoder(config.profile)?;
        let parse = make("aacparse")?;
        let queue_out = queue(0, 2_000_000_000)?;
        let tail = [audio_valve.clone(), mixed_caps, encoder, parse, queue_out];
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
        encoder_name,
        video_size: sized,
        framerate,
        rate_summary,
        profile: config.profile,
        mic: mic_source,
        valves,
        pause_offset,
        paused_since: None,
        frames,
        video_source,
        video_entry,
        audio_sources,
    })
}

/// What every audio branch carries. Defined once because it has to be applied
/// twice: on each source, so audiomixer will accept them, and again after the
/// mixer, whose output is otherwise negotiated down to whatever the encoder
/// will tolerate.
fn audio_caps() -> gst::Caps {
    gst::Caps::builder("audio/x-raw")
        .field("rate", 48_000i32)
        .field("channels", 2i32)
        .build()
}

/// `pulsesrc → queue → audioconvert → audioresample → caps`, as a linkable chain.
fn audio_source(device: &str, profile: RecordingProfile) -> Result<Vec<gst::Element>> {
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
    let resample = make("audioresample")?;
    try_arg(
        &resample,
        "quality",
        &profile.resample_quality().to_string(),
    );

    // Pin the format every branch hands downstream. audiomixer refuses to mix
    // inputs whose caps differ, and a mono microphone alongside a stereo
    // monitor is the normal case rather than an edge one — without this the
    // mix depends on which branch negotiates first.
    let caps = make("capsfilter")?;
    caps.set_property("caps", audio_caps());

    Ok(vec![
        source,
        // Raw audio is cheap, so cap this one by time rather than count.
        queue(0, 2_000_000_000)?,
        make("audioconvert")?,
        resample,
        caps,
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
) -> Result<Recorded> {
    gst::init()?;

    let backend = match watch_portal_backend().await {
        Ok(backend) => backend,
        Err(e) => {
            stream.close().await;
            return Err(e);
        }
    };

    let mut recording = match build(&config, &stream) {
        Ok(recording) => recording,
        Err(e) => {
            stream.close().await;
            return Err(e);
        }
    };

    eprintln!(
        "cosmic-recorder: encoder={} profile={} output={}x{}@{} rate={}",
        recording.encoder_name,
        recording.profile.label(),
        recording.video_size.0,
        recording.video_size.1,
        recording.framerate,
        recording.rate_summary,
    );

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

    let result = run_until_stopped(&mut recording, stop, control, backend).await;
    shut_down(&recording.pipeline).await;
    // The compositor keeps capturing until the session is closed, so this must
    // happen on every path out, not just the happy one.
    stream.close().await;

    let capture_lost = match result {
        Ok(capture_lost) => capture_lost,
        Err(e) => {
            // Without a clean EOS the mp4 has no header and cannot play —
            // don't leave the corpse in the save folder.
            let _ = fs::remove_file(&recording.output);
            return Err(e);
        }
    };

    // EOS completing is not proof of a usable file: mp4mux writes an empty one
    // if a branch never produced data.
    let written = fs::metadata(&recording.output)
        .map(|m| m.len())
        .unwrap_or(0);
    if written < MIN_USABLE_OUTPUT {
        let _ = fs::remove_file(&recording.output);
        bail!(
            "the recording finished but produced only {written} bytes — no usable video was \
             captured, so nothing was saved"
        );
    }
    Ok(Recorded {
        path: recording.output,
        capture_lost,
    })
}

/// The process behind COSMIC's screencast portal. When it dies, every stream
/// it was serving dies with it: `pipewiresrc` just stops receiving frames, and
/// the portal frontend sends the client no `Session.Closed`. The bus name
/// dropping is the only notice.
const PORTAL_BACKEND: &str = "org.freedesktop.impl.portal.desktop.cosmic";

async fn watch_portal_backend() -> Result<zbus::fdo::NameOwnerChangedStream> {
    let connection = zbus::Connection::session().await?;
    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    dbus.receive_name_owner_changed_with_args(&[(0, PORTAL_BACKEND)])
        .await
        .context("cannot watch the screencast portal")
}

async fn portal_backend_lost(changes: &mut zbus::fdo::NameOwnerChangedStream) {
    use futures_util::StreamExt;
    while let Some(change) = changes.next().await {
        if change.args().is_ok_and(|args| args.new_owner().is_none()) {
            return;
        }
    }
    std::future::pending().await
}

/// GStreamer state changes block, and on a pipeline with a dead source they
/// can block indefinitely. Run off the async runtime, and give up waiting
/// rather than leave the caller stuck on "Saving…".
async fn shut_down(pipeline: &gst::Pipeline) {
    let pipeline = pipeline.clone();
    let stopping = tokio::task::spawn_blocking(move || {
        let _ = pipeline.set_state(gst::State::Null);
    });
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, stopping)
        .await
        .is_err()
    {
        eprintln!("cosmic-recorder: the pipeline did not shut down; abandoning it");
    }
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
///
/// Returns whether the screen capture was lost before the user stopped. That
/// is not an error: everything captured until then is still worth saving.
async fn run_until_stopped(
    recording: &mut Recording,
    mut stop: oneshot::Receiver<()>,
    mut control: mpsc::UnboundedReceiver<Control>,
    mut backend: zbus::fdo::NameOwnerChangedStream,
) -> Result<bool> {
    use futures_util::StreamExt;
    use gst::MessageView;

    let describe = |e: &gst::message::Error| {
        anyhow::anyhow!("{} ({})", e.error(), e.debug().unwrap_or_default())
    };
    let video_source = recording.video_source.clone();
    let from_capture = move |msg: &gst::Message| msg.src() == Some(video_source.upcast_ref());
    let report_lost = || {
        eprintln!(
            "cosmic-recorder: the screen capture ended unexpectedly (the screen-share portal \
             stopped); saving what was recorded"
        )
    };

    let bus = recording.pipeline.bus().expect("pipeline has no bus");
    let mut messages = bus.stream_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]);

    // GStreamer never errors on a stream that delivers nothing; the muxer just
    // waits, and we would report "Saved" for a zero-byte file.
    let frame_deadline = tokio::time::sleep(NO_FRAME_TIMEOUT);
    tokio::pin!(frame_deadline);
    let mut frames_checked = false;
    let mut capture_lost = false;

    loop {
        tokio::select! {
            // Sender dropped counts as a stop request too.
            _ = &mut stop => break,
            _ = portal_backend_lost(&mut backend) => {
                report_lost();
                capture_lost = true;
                break;
            }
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
                let Some(msg) = msg else {
                    bail!("pipeline stopped unexpectedly");
                };
                match msg.view() {
                    MessageView::Error(_) if from_capture(&msg) => {
                        report_lost();
                        capture_lost = true;
                        break;
                    }
                    MessageView::Error(e) => bail!("recording failed: {}", describe(e)),
                    _ => bail!("pipeline stopped unexpectedly"),
                }
            }
        }
    }

    // A closed valve would swallow the last buffers; reopen before finalizing.
    apply_control(recording, Control::SetPaused(false));

    // Not `pipeline.send_event`: that hands EOS to each source, and a source
    // can block taking it. With the capture gone the muxer waits on video
    // forever, the audio branch backs up behind it, and pulsesrc never
    // returns from the EOS — which, called here, froze the whole task. Ending
    // video first unblocks the muxer, and the blocking calls run off the
    // runtime so the timeout below always fires.
    let video_entry = recording.video_entry.clone();
    let audio_sources = recording.audio_sources.clone();
    tokio::task::spawn_blocking(move || {
        video_entry.send_event(gst::event::Eos::new());
        for source in &audio_sources {
            source.send_event(gst::event::Eos::new());
        }
    });

    tokio::time::timeout(FINALIZE_TIMEOUT, async {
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
                        MessageView::Eos(_) => return Ok(capture_lost),
                        // The capture can die while the rest finalizes; the
                        // video branch has already been ended, so carry on.
                        MessageView::Error(_) if from_capture(&msg) => {
                            if !capture_lost {
                                report_lost();
                            }
                            capture_lost = true;
                        }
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
    fn bitrate_scales_with_pixels_framerate_and_profile() {
        let high_1080p60 = bitrate_for(1920, 1080, 60, RecordingProfile::High);
        assert_eq!(high_1080p60, 16_174);
        assert!(bitrate_for(3840, 2160, 60, RecordingProfile::High) > high_1080p60);
        assert!(bitrate_for(1920, 1080, 30, RecordingProfile::High) < high_1080p60);
        assert!(bitrate_for(1920, 1080, 60, RecordingProfile::Maximum) > high_1080p60);
        // Clamped at both ends rather than trailing off or growing forever.
        assert_eq!(bitrate_for(1, 1, 30, RecordingProfile::Balanced), 2_000);
        assert_eq!(
            bitrate_for(15360, 8640, 60, RecordingProfile::Maximum),
            80_000
        );
    }

    #[test]
    fn new_recordings_default_to_high_quality_60_fps() {
        let config = Config::default();
        assert_eq!(config.profile, RecordingProfile::High);
        assert_eq!(config.framerate, FrameRate::Fps60);
    }

    /// The bug this guards: `set_property_from_str` panics on a value the
    /// driver's enum does not contain, so a rejected string used to take the
    /// recorder down as a recording started.
    #[test]
    fn a_rejected_property_value_is_reported_not_fatal() {
        if gst::init().is_err() {
            return;
        }
        let Ok(scale) = gst::ElementFactory::make("videoscale").build() else {
            return;
        };
        assert!(!set_arg(&scale, "method", "not-a-scaling-method"));
        assert!(!set_arg(&scale, "no-such-property-exists", "1"));
        assert!(set_arg(&scale, "method", "lanczos"));
    }

    /// Constructing an encoder proves nothing: `vaapih264enc` accepts
    /// `rate-control=cbr` and only then fails, at the point where a user's
    /// recording would die. Every profile has to survive real frames.
    #[test]
    fn every_profile_actually_encodes() {
        if gst::init().is_err() {
            return;
        }
        for profile in [
            RecordingProfile::Balanced,
            RecordingProfile::High,
            RecordingProfile::Maximum,
        ] {
            let Ok((encoder, name, rate)) = video_encoder(8_000, profile, 30) else {
                continue; // no encoder installed at all
            };
            let pipeline = gst::Pipeline::new();
            let src = make("videotestsrc").unwrap();
            src.set_property("num-buffers", 12i32);
            let convert = make("videoconvert").unwrap();
            let caps = make("capsfilter").unwrap();
            caps.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 640i32)
                    .field("height", 360i32)
                    .field("framerate", gst::Fraction::new(30, 1))
                    .build(),
            );
            let sink = make("fakesink").unwrap();
            let chain = [&src, &convert, &caps, &encoder, &sink];
            pipeline.add_many(chain).unwrap();
            gst::Element::link_many(chain).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            let outcome = pipeline.bus().unwrap().timed_pop_filtered(
                gst::ClockTime::from_seconds(30),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            let _ = pipeline.set_state(gst::State::Null);
            match outcome {
                Some(message) if message.type_() == gst::MessageType::Error => {
                    panic!("{profile:?} chose {name} ({rate}), which then failed: {message:?}")
                }
                None => panic!("{profile:?} chose {name} ({rate}), which produced nothing"),
                Some(_) => {}
            }
        }
    }

    /// High Profile is requested downstream, so an encoder that cannot produce
    /// it must be detected rather than handed caps it will refuse.
    #[test]
    fn high_profile_is_only_requested_where_it_is_supported() {
        if gst::init().is_err() {
            return;
        }
        for name in VIDEO_ENCODERS {
            if gst::ElementFactory::find(name).is_none() {
                continue;
            }
            // Whatever the answer, it must match what the factory advertises.
            let advertised = gst::ElementFactory::find(name)
                .unwrap()
                .static_pad_templates()
                .iter()
                .any(|t| {
                    t.direction() == gst::PadDirection::Src
                        && t.caps().can_intersect(&high_profile_caps())
                });
            assert_eq!(advertises_high_profile(name), advertised, "{name}");
        }
        // An element that emits no H.264 at all must never be asked for it.
        assert!(!advertises_high_profile("videoscale"));
        assert!(!advertises_high_profile("no-such-element-anywhere"));
    }

    /// Software encoding competes for CPU with whatever is on screen, so it
    /// must never be chosen while a hardware encoder is installed.
    #[test]
    fn hardware_encoders_outrank_software_ones() {
        const HARDWARE: &[&str] = &[
            "vah264enc",
            "vaapih264enc",
            "vah264lpenc",
            "nvh264enc",
            "qsvh264enc",
        ];
        if gst::init().is_err()
            || !HARDWARE
                .iter()
                .any(|name| gst::ElementFactory::find(name).is_some())
        {
            return;
        }
        for profile in [
            RecordingProfile::Balanced,
            RecordingProfile::High,
            RecordingProfile::Maximum,
        ] {
            let (_, name, _) = video_encoder(16_000, profile, 60).unwrap();
            assert!(
                HARDWARE.contains(&name),
                "{profile:?} chose software {name} while hardware was available"
            );
        }
    }

    #[test]
    fn installed_encoder_accepts_every_profile() {
        if gst::init().is_err()
            || !VIDEO_ENCODERS
                .iter()
                .any(|name| gst::ElementFactory::find(name).is_some())
        {
            return;
        }
        for profile in [
            RecordingProfile::Balanced,
            RecordingProfile::High,
            RecordingProfile::Maximum,
        ] {
            let (_, name, _) = video_encoder(16_000, profile, 60).unwrap();
            assert!(VIDEO_ENCODERS.contains(&name));
        }
    }
}
