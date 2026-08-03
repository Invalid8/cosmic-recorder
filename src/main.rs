mod app;
mod cli;
mod config;
mod icons;
mod outputs;
mod overlay;
mod recorder;
mod shortcut;
mod theme;
mod tray;

use std::path::PathBuf;

use anyhow::{Result, bail};

use recorder::{Config, FrameRate, RecordingProfile, Region, SoundMix};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
cosmic-recorder — screen recorder for the COSMIC desktop

USAGE:
  cosmic-recorder            launch the graphical app
                             (if one is already running, it is told to stop
                              its recording instead)
  cosmic-recorder --record   start recording (launching the app if needed);
                             stops instead if a recording is running
  cosmic-recorder --stop     stop the running instance's recording
  cosmic-recorder --cli      record in the terminal until Ctrl+C

OPTIONS (with --cli):
  --audio <mic|system|both>    capture microphone, system audio, or a mix
  --region <X,Y,WxH>           record only that part of the screen
  --quality <native|1080|720>  cap the output resolution
  --profile <balanced|high|maximum>
                                choose encoding effort and visual quality
  --fps <30|60>                set the output frame rate
  --mic-device <NAME>          capture device name (see --check)
  --save-dir <PATH>            where to write (default: your Videos folder)

OTHER:
  --check                    report which encoders and devices are available
  --remove-shortcut          remove the Super+Shift+S stop shortcut this app
                             adds to COSMIC's custom shortcuts
  -V, --version              print the version
  -h, --help                 show this help";

/// Where the GUI instance advertises its pid, so `--stop`, relaunches, and
/// the Super+Shift+S shortcut can signal it.
pub fn pid_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("cosmic-recorder.pid")
}

/// The pid in the pidfile, but only if it still belongs to *us*.
///
/// After an unclean exit the pidfile survives. Checking merely that
/// `/proc/<pid>` exists is not enough — the kernel recycles pids, so a stale
/// file can name an unrelated process, and `--stop` would then deliver
/// SIGUSR1 to it. Comparing `/proc/<pid>/comm` closes that.
fn running_instance() -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(pid_path())
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    // Linux truncates comm to 15 bytes, so match on the prefix.
    let expected = env!("CARGO_BIN_NAME");
    let limit = expected.len().min(15);
    (comm.trim() == &expected[..limit]).then_some(pid)
}

/// SIGUSR1 asks the instance to stop its recording (or countdown).
fn signal_stop(pid: u32) -> bool {
    send_signal(pid, libc::SIGUSR1)
}

/// SIGHUP asks the instance to toggle recording (start if idle, stop if not).
fn signal_record_toggle(pid: u32) -> bool {
    send_signal(pid, libc::SIGHUP)
}

/// One syscall. This used to fork a `kill` process, which needed `procps`
/// installed and left the child unreaped.
fn send_signal(pid: u32, signal: i32) -> bool {
    // SAFETY: `kill` with a pid we have just verified belongs to this program.
    // It cannot do anything but deliver a signal or fail with ESRCH/EPERM.
    unsafe { libc::kill(pid as libc::pid_t, signal) == 0 }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("cosmic-recorder {VERSION}");
        return Ok(());
    }
    if args.iter().any(|a| a == "--check") {
        print!(
            "cosmic-recorder {VERSION}\n\n{}",
            recorder::registry_report()
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--remove-shortcut") {
        return match shortcut::remove() {
            Ok(true) => {
                println!("removed the Super+Shift+S stop shortcut");
                Ok(())
            }
            Ok(false) => {
                println!("no Super+Shift+S stop shortcut was set");
                Ok(())
            }
            Err(e) => bail!("{e}"),
        };
    }

    // Internal: the click-through region border drawn during a recording.
    // Runs alongside the main instance, so it must skip the pidfile logic.
    if let Some(i) = args.iter().position(|a| a == "--overlay") {
        let value = args.get(i + 1).map(String::as_str).unwrap_or_default();
        return overlay::run(Region::parse(value)?);
    }

    if args.iter().any(|a| a == "--stop") {
        return match running_instance() {
            Some(pid) if signal_stop(pid) => {
                println!("asked the running recorder to stop");
                Ok(())
            }
            Some(_) => bail!("found a running recorder but could not signal it"),
            None => {
                println!("cosmic-recorder is not running");
                Ok(())
            }
        };
    }

    if args.iter().any(|a| a == "--cli") {
        return cli::run(parse_config(&args)?);
    }

    let record_now = args.iter().any(|a| a == "--record");

    // Single instance: a second launch signals the first instead of
    // stacking docks — `--record` toggles recording, a plain launch stops
    // a running recording.
    if let Some(pid) = running_instance() {
        if record_now {
            signal_record_toggle(pid);
            println!("asked the running recorder to start/stop recording");
        } else {
            signal_stop(pid);
            println!("cosmic-recorder is already running — asked it to stop its recording");
        }
        return Ok(());
    }

    #[cfg(feature = "dev-ui")]
    let ui_state = args
        .iter()
        .position(|a| a == "--ui-state")
        .and_then(|i| args.get(i + 1).cloned());
    #[cfg(not(feature = "dev-ui"))]
    let ui_state = None;

    let _ = std::fs::write(pid_path(), std::process::id().to_string());
    let result = app::run(ui_state, record_now);
    let _ = std::fs::remove_file(pid_path());
    result
}

fn parse_config(args: &[String]) -> Result<Config> {
    let mut config = Config::default();
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        match arg {
            "--cli" => {}
            "--audio" => {
                config.mix = match iter.next() {
                    Some("mic") => SoundMix::Mic,
                    Some("system") => SoundMix::System,
                    Some("both") => SoundMix::MicAndSystem,
                    other => bail!("--audio needs 'mic', 'system' or 'both', got {other:?}"),
                }
            }
            "--region" => {
                let value = iter.next().unwrap_or_default();
                config.region = Some(Region::parse(value)?);
            }
            "--mic-device" => {
                let value = iter.next().unwrap_or_default();
                if value.is_empty() {
                    bail!("--mic-device needs a device name (see --check)");
                }
                config.mic_device = Some(value.to_owned());
            }
            "--save-dir" => {
                let value = iter.next().unwrap_or_default();
                if value.is_empty() {
                    bail!("--save-dir needs a path");
                }
                config.save_dir = Some(PathBuf::from(value));
            }
            "--quality" => {
                config.quality = match iter.next() {
                    Some("native") => recorder::Quality::Native,
                    Some("1080") => recorder::Quality::P1080,
                    Some("720") => recorder::Quality::P720,
                    other => bail!("--quality needs 'native', '1080' or '720', got {other:?}"),
                }
            }
            "--profile" => {
                config.profile = match iter.next() {
                    Some("balanced") => RecordingProfile::Balanced,
                    Some("high") => RecordingProfile::High,
                    Some("maximum") | Some("max") => RecordingProfile::Maximum,
                    other => {
                        bail!("--profile needs 'balanced', 'high' or 'maximum', got {other:?}")
                    }
                }
            }
            "--fps" => {
                config.framerate = match iter.next() {
                    Some("30") => FrameRate::Fps30,
                    Some("60") => FrameRate::Fps60,
                    other => bail!("--fps needs '30' or '60', got {other:?}"),
                }
            }
            other => bail!("unknown option {other:?} (see --help)"),
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_accepts_recording_quality_controls() {
        let args = ["--cli", "--profile", "maximum", "--fps", "30"]
            .map(String::from)
            .to_vec();
        let config = parse_config(&args).unwrap();
        assert_eq!(config.profile, RecordingProfile::Maximum);
        assert_eq!(config.framerate, FrameRate::Fps30);
    }
}
