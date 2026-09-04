#!/usr/bin/env bash
# Build a .deb for cosmic-recorder.
#
# No debhelper, no cargo-deb, no root: cargo builds the binaries, this
# assembles a tree and dpkg-deb turns it into a package.
#
#   ./packaging/build-deb.sh          → dist/cosmic-recorder_<version>_<arch>.deb
#
# See docs/packaging.md for what goes where and why the dependency list looks
# the way it does.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# The single source of truth for the version is [workspace.package].
version="$(sed -n '/^\[workspace\.package\]/,/^\[/p' Cargo.toml \
           | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -1)"
[ -n "$version" ] || { echo "could not read the version from Cargo.toml" >&2; exit 1; }

arch="$(dpkg --print-architecture)"
pkg="cosmic-recorder_${version}_${arch}"
stage="target/deb/$pkg"

echo "==> building release binaries"
cargo build --release --workspace

echo "==> staging $stage"
rm -rf "$stage"
install -d "$stage/DEBIAN" \
           "$stage/usr/bin" \
           "$stage/usr/share/applications" \
           "$stage/usr/share/icons/hicolor/scalable/apps" \
           "$stage/usr/share/doc/cosmic-recorder"

install -Dm755 target/release/cosmic-recorder        "$stage/usr/bin/cosmic-recorder"
install -Dm755 target/release/cosmic-recorder-applet "$stage/usr/bin/cosmic-recorder-applet"
install -Dm644 assets/cosmic-recorder.desktop        "$stage/usr/share/applications/cosmic-recorder.desktop"
install -Dm644 assets/cosmic-recorder-applet.desktop "$stage/usr/share/applications/cosmic-recorder-applet.desktop"
install -Dm644 assets/cosmic-recorder.svg            "$stage/usr/share/icons/hicolor/scalable/apps/cosmic-recorder.svg"
install -Dm644 README.md                             "$stage/usr/share/doc/cosmic-recorder/README.md"

# Debian wants the changelog gzipped at maximum compression.
gzip -9nc CHANGELOG.md > "$stage/usr/share/doc/cosmic-recorder/changelog.gz"
chmod 644 "$stage/usr/share/doc/cosmic-recorder/changelog.gz"

cat > "$stage/usr/share/doc/cosmic-recorder/copyright" <<'EOF'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: cosmic-recorder
Source: https://github.com/Invalid8/cosmic-recorder

Files: *
License: GPL-3.0-or-later
 This program is free software: you can redistribute it and/or modify it under
 the terms of the GNU General Public License as published by the Free Software
 Foundation, either version 3 of the License, or (at your option) any later
 version.
 .
 This program is distributed in the hope that it will be useful, but WITHOUT
 ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
 FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
 .
 On Debian systems the full text of the GNU General Public License version 3
 can be found in /usr/share/common-licenses/GPL-3.

Files: assets/Inter-400.ttf assets/Inter-700.ttf assets/Geist-800.ttf
       assets/PlexMono-700.ttf assets/lucide.ttf
License: OFL-1.1 and ISC
 The bundled Inter, Geist and IBM Plex Mono fonts are licensed under the SIL
 Open Font License 1.1; the Lucide icon font is licensed under the ISC
 license.
EOF
chmod 644 "$stage/usr/share/doc/cosmic-recorder/copyright"

# Depends is hand-written rather than computed: there is no dpkg-shlibdeps
# step here, and the encoder rows are deliberately alternatives — the recorder
# walks the GStreamer registry and uses the first encoder it finds, so hard
# requirements would make the package uninstallable on machines that have a
# different (perfectly good) one.

# The libraries the binaries actually link, computed rather than guessed.
# GStreamer *plugins* are dlopen'd at runtime, so shlibdeps cannot see them —
# those are the hand-written rows below, and each one was verified with
# `dpkg -S` against the .so the element really comes from.
echo "==> computing library dependencies"
shlibs="libc6, libgcc-s1, libglib2.0-0t64, libgstreamer1.0-0, libxkbcommon0"
if command -v dpkg-shlibdeps >/dev/null; then
    tmp="$(mktemp -d)"
    mkdir -p "$tmp/debian"
    printf 'Source: cosmic-recorder\nPackage: cosmic-recorder\nArchitecture: %s\n' "$arch" \
        > "$tmp/debian/control"
    computed="$(cd "$tmp" && dpkg-shlibdeps -O --ignore-missing-info \
        "$root/target/release/cosmic-recorder" \
        "$root/target/release/cosmic-recorder-applet" 2>/dev/null \
        | sed -n 's/^shlibs:Depends=//p')"
    rm -rf "$tmp"
    [ -n "$computed" ] && shlibs="$computed"
fi
echo "    $shlibs"

cat > "$stage/DEBIAN/control" <<EOF
Package: cosmic-recorder
Version: $version
Section: video
Priority: optional
Architecture: $arch
Maintainer: Invalid8 <b.fadamitan2019@gmail.com>
Homepage: https://github.com/Invalid8/cosmic-recorder
Depends: $shlibs,
 pipewire,
 gstreamer1.0-pipewire,
 gstreamer1.0-plugins-base,
 gstreamer1.0-plugins-good,
 gstreamer1.0-plugins-bad
Recommends: xdg-desktop-portal-cosmic | xdg-desktop-portal-wlr | xdg-desktop-portal,
 pipewire-pulse | pulseaudio,
 gstreamer1.0-vaapi | gstreamer1.0-plugins-va,
 gstreamer1.0-plugins-ugly,
 gstreamer1.0-libav | gstreamer1.0-fdkaac,
 libvulkan1, mesa-vulkan-drivers
Description: Screen recorder for the COSMIC desktop
 A screen recorder with a floating dock that sits above every workspace.
 Records the full screen or a dragged-out region, with microphone, system
 audio, or both mixed together, straight to H.264 MP4.
 .
 Capture goes through the xdg-desktop-portal ScreenCast API, so COSMIC grants
 permission once and PipeWire delivers the frames; GStreamer encodes them,
 preferring hardware VA-API H.264 when the machine has it.
 .
 Ships a COSMIC panel applet alongside the app for starting and stopping a
 recording from the panel.
EOF

echo "==> building the package"
mkdir -p dist
# Root-owned files without needing root.
dpkg-deb --root-owner-group --build "$stage" "dist/$pkg.deb" >/dev/null

echo
echo "dist/$pkg.deb"
dpkg-deb --info "dist/$pkg.deb" | sed -n '/^ Package/,$p'
echo
dpkg-deb --contents "dist/$pkg.deb" | awk '{print $6, $3" bytes"}'
