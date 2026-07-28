#!/usr/bin/env bash
# Record a demo of the recorder, using the recorder.
#
# The GUI hides itself while recording, so it cannot film its own dock. But
# `--cli` is dispatched before the single-instance check, so a headless capture
# can run alongside a normal GUI session and film everything: the dock, the
# settings panel, the capture picker, dragging, the countdown, the pill.
#
#   ./packaging/record-demo.sh            full screen, 40 s
#   ./packaging/record-demo.sh 25         full screen, 25 s
#   ./packaging/record-demo.sh 40 gif     also write a README-sized GIF
#
# It counts you in, records, stops on its own, and prints where the file went.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
seconds="${1:-40}"
want_gif="${2:-}"
out="${DEMO_DIR:-$HOME/Videos}"
bin="$(command -v cosmic-recorder || echo "$root/target/release/cosmic-recorder")"

mkdir -p "$out"
before="$(ls -1 "$out"/recording-*.mp4 2>/dev/null | tail -1 || true)"

cat <<EOF
Recording the whole screen for ${seconds}s.

Suggested run of show:
  1. drag the dock somewhere by the grip dots
  2. open the capture picker, pick a region, drag one out
  3. open settings, change the sound mix
  4. press record — countdown, then the pill with its timer
  5. pause, resume, stop

Tip: this terminal will be in the shot. Minimise it now; the recording stops on
its own, so you do not need to come back to it.
EOF

for i in 5 4 3 2 1; do printf "\rstarting in %d… " "$i"; sleep 1; done
printf "\rrecording — %ss\n" "$seconds"

"$bin" --cli --save-dir "$out" >/dev/null 2>&1 &
pid=$!
sleep "$seconds"
kill -INT "$pid" 2>/dev/null || true
# Give mp4mux time to write its header; without EOS the file will not play.
for _ in $(seq 1 20); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
kill -9 "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true

file="$(ls -1t "$out"/recording-*.mp4 2>/dev/null | head -1 || true)"
if [ -z "$file" ] || [ "$file" = "$before" ]; then
    echo "no recording was produced — run '$bin --check' to see what is missing" >&2
    exit 1
fi
printf '\n%s\n  %s  %s\n' "saved" "$file" "$(ffprobe -v error -show_entries format=duration \
    -of default=noprint_wrappers=1:nokey=1 "$file" 2>/dev/null | cut -c1-5)s"

if [ "$want_gif" = "gif" ]; then
    gif="${file%.mp4}.gif"
    echo "building a GIF (two passes, so the palette is not muddy)…"
    # A shared palette beats per-frame dithering for UI footage, and 12 fps at
    # 960px keeps a README GIF to a sane size.
    ffmpeg -v error -y -i "$file" -vf "fps=12,scale=960:-1:flags=lanczos,palettegen=stats_mode=diff" \
        /tmp/demo-palette.png
    ffmpeg -v error -y -i "$file" -i /tmp/demo-palette.png \
        -lavfi "fps=12,scale=960:-1:flags=lanczos[v];[v][1:v]paletteuse=dither=bayer:bayer_scale=3" \
        "$gif"
    rm -f /tmp/demo-palette.png
    printf '  %s  %s\n' "$gif" "$(du -h "$gif" | cut -f1)"
    echo
    echo "GitHub renders GIFs inline in a README; keep it under ~10 MB or it will not autoplay."
fi
