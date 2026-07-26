# Versioning and packaging

## Versioning

Semantic versioning, with the version set once in the workspace and inherited
by both crates:

```toml
[workspace.package]
version = "0.2.0"
```

```toml
# Cargo.toml and applet/Cargo.toml
version.workspace = true
```

so `cosmic-recorder` and `cosmic-recorder-applet` can never drift apart. The
binary reports it:

```
$ cosmic-recorder --version
cosmic-recorder 0.2.0
```

Pre-1.0, the minor number moves for behaviour changes and the patch number for
fixes. Reaching 1.0 means: region recording correct on multi-monitor, and the
surface-morph timing workarounds replaced by per-mode surfaces — the two items
still open in [known-issues.md](known-issues.md).

`CHANGELOG.md` is [Keep a Changelog](https://keepachangelog.com/) format.

### Releasing

```bash
# 1. bump [workspace.package] version in Cargo.toml
# 2. move CHANGELOG.md's "Unreleased" section under the new version
cargo build --release && cargo test
./packaging/build-deb.sh
git commit -am "release 0.2.0" && git tag -a v0.2.0 -m "0.2.0"
```

## The `.deb`

`packaging/build-deb.sh` builds release binaries and assembles a package with
`dpkg-deb`. It needs no `debhelper`, no `cargo-deb`, and no root.

```bash
./packaging/build-deb.sh          # → dist/cosmic-recorder_0.2.0_amd64.deb
sudo apt install ./dist/cosmic-recorder_0.2.0_amd64.deb
```

### What lands where

| Path | From |
|---|---|
| `/usr/bin/cosmic-recorder` | `target/release/cosmic-recorder` |
| `/usr/bin/cosmic-recorder-applet` | `target/release/cosmic-recorder-applet` |
| `/usr/share/applications/cosmic-recorder.desktop` | `assets/` |
| `/usr/share/applications/cosmic-recorder-applet.desktop` | `assets/` |
| `/usr/share/icons/hicolor/scalable/apps/cosmic-recorder.svg` | `assets/` |
| `/usr/share/doc/cosmic-recorder/{README.md,changelog.gz,copyright}` | repo root |

Installing to `/usr/bin` also fixes the applet's binary lookup by
construction: both binaries end up in the same directory, which is the first
place the applet looks.

### Dependencies

The dependency list has two halves, because they are discovered two different
ways:

- **Linked libraries are computed** by `dpkg-shlibdeps`, which reads the
  binaries' `DT_NEEDED` entries and maps them to versioned package
  dependencies. The script falls back to a hard-coded list if `dpkg-dev` is not
  installed.
- **GStreamer plugins are hand-listed**, because they are `dlopen`ed at
  runtime and no tool can see them from the binary. Every one was verified with
  `dpkg -S` against the `.so` the element really loads from — see the table in
  [runtime-dependencies.md](runtime-dependencies.md).

That second half was got wrong the first time: `pulsesrc` was assumed to live
in `gstreamer1.0-pulseaudio`, and the package would not configure. It is in
`gstreamer1.0-plugins-good`. **Do not guess these — check with `dpkg -S`.**

Two further choices are deliberate:

- **Encoders get no `Depends` row.** `h264parse` already makes
  `gstreamer1.0-plugins-bad` mandatory, and that package also ships
  `vah264lpenc`, `openh264enc` and `voaacenc` — so an H.264 and an AAC encoder
  are guaranteed. Faster/better ones are `Recommends`, since `pick_encoder`
  takes whichever it finds. Requiring `x264enc` would make the package
  uninstallable on a machine with hardware VA-API and no `plugins-ugly`.
- **`xdg-desktop-portal-cosmic` is `Recommends`, not `Depends`.** The app is
  built for COSMIC but works on any desktop whose portal implements
  ScreenCast, and hard-depending would drag COSMIC onto other desktops.

Verify a build's dependencies really resolve before shipping it:

```bash
dpkg-deb -f dist/cosmic-recorder_*.deb Depends | tr ',' '\n' \
  | sed 's/(.*)//' | tr -d ' ' | grep -v '^$' \
  | xargs -I{} sh -c 'dpkg-query -W -f="{} \${Status}\n" {} 2>/dev/null || echo "{} MISSING"'
```

### Verifying a build

```bash
dpkg-deb --info    dist/cosmic-recorder_0.2.0_amd64.deb   # control fields
dpkg-deb --contents dist/cosmic-recorder_0.2.0_amd64.deb  # file list
lintian            dist/cosmic-recorder_0.2.0_amd64.deb   # policy check
```

### Reproducibility

The applet depends on `libcosmic` **from git**, so `cargo build` needs network
access and `git`. The revision is pinned, so the *result* is deterministic, but
the build is not offline. For a build environment without network:

```bash
cargo vendor vendor/ >> .cargo/config.toml
```

That is the remaining gap between "reproducible" and "hermetic".

### Binary size

Release binaries are ~25 MB each before stripping — almost entirely wgpu,
iced and cosmic-text, and doubled across the two binaries because libcosmic
vendors its own copy of iced. `[profile.release]` sets `strip = "symbols"` and
`lto = "thin"`, which is most of what is available without giving up the
software-rendering fallback.
