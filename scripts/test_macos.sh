#!/bin/bash
# Verify Finder dispatch and frame content on the packaged software renderer.
set -euo pipefail
pictures=$2
mkdir -p "$pictures"
folder=$(mktemp -d)
ditto -x -k "$1" "$folder"
app=$folder/Albumen.app
program=$app/Contents/MacOS/albumen
"$program" --help
"$program" --smoke-test
mkdir "$folder/photos"
for n in 0 1 2; do
  python3 scripts/check_picture.py create "$folder/$n.png" "$n"
done
cp "$folder/0.png" "$folder/photos/0.png"
sips -s format jpeg "$folder/1.png" --out "$folder/photos/1.jpg" >/dev/null
sips -s format heic "$folder/2.png" --out "$folder/photos/2.heic" >/dev/null
swiftc scripts/make_movie.swift -o "$folder/make_movie"
for codec in h264 hevc; do
  "$folder/make_movie" "$folder/$codec.mp4" "$codec"
  ALBUMEN_TEST_MEDIA=1 "$program" --smoke-test "$folder/$codec.mp4"
done
# Samsung-style JPEG with a bounded MP4 followed by a directory marker.
cat "$folder/photos/1.jpg" "$folder/h264.mp4" > "$folder/motion.jpg"
printf SEFT >> "$folder/motion.jpg"
ALBUMEN_TEST_MEDIA=1 "$program" --smoke-test "$folder/motion.jpg"
picture() {
  sleep "$2"
  screencapture -x "$pictures/$1.png"
  if [ "$#" = 3 ]; then
    sips -s format bmp "$pictures/$1.png" --out "$folder/check.bmp" >/dev/null
    python3 scripts/check_picture.py check "$folder/check.bmp" "$3"
  fi
}
osascript -e 'tell application "System Events" to tell appearance preferences to set dark mode to false'
open -a "$app"
picture library 6
for file in 0.png 1.jpg 2.heic; do
  open -a "$app" "$folder/photos/$file"
  picture "viewer-$file" 5 "$(echo "$file" | cut -d. -f1)"
  test "$(pgrep -f "$program" | wc -l)" -eq 1
done
osascript -e 'tell application "System Events" to tell appearance preferences to set dark mode to true'
picture viewer-dark 4 2
# UI scripting requires Accessibility on the runner. Report a missing grant.
if osascript -e 'tell application "System Events" to key code 123'; then
  picture viewer-previous 3 1
  osascript -e 'tell application "System Events" to keystroke "+"'
  picture viewer-zoom 3 1
else
  echo "::warning::No Accessibility grant for keyboard navigation and zoom"
fi
pkill -f "$program" || true
sleep 2
# Capture H.264, HEVC and Motion Photo playback on the software renderer.
# The synthetic clips are 2 s long, so sample after ~1 s while they are playing.
capture_bg() {
  local name=$1
  local wait_s=$2
  shift 2
  "$program" --renderer software "$@" &
  local pid=$!
  picture "$name" "$wait_s"
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  sleep 1
}
capture_bg video-h264 1.5 "$folder/h264.mp4"
capture_bg video-hevc 1.5 "$folder/hevc.mp4"
"$program" --renderer software "$folder/motion.jpg" &
pid=$!
picture motion-photo 3
if osascript -e 'tell application "System Events" to key code 49'; then
  picture motion-playing 1
else
  echo "::warning::No Accessibility grant for Motion Photo Space playback capture"
fi
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
sleep 1
# Capture the editor when Accessibility UI scripting can activate the "Edit photo" button.
"$program" --renderer software "$folder/photos/0.png" &
pid=$!
sleep 4
if osascript <<'APPLESCRIPT'
tell application "System Events"
  tell process "albumen"
    set frontmost to true
    repeat with el in (entire contents of window 1)
      try
        if (role of el is "AXButton") and ((description of el is "Edit photo") or (title of el is "Edit photo")) then
          click el
          return
        end if
      end try
    end repeat
    error "Edit photo button not found"
  end tell
end tell
APPLESCRIPT
then
  picture editor 2
else
  echo "::warning::No Accessibility grant (or button lookup failed) for editor capture"
fi
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
sleep 1
"$program" --renderer femtovg "$folder/photos/0.png" &
pid=$!
picture experimental-opengl 6
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
sleep 2
"$program" --locale zh_CN &
pid=$!
picture library-zh 6
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
