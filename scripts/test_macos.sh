#!/bin/bash
# test_macos.sh <archive> <folder for pictures>: starts the packaged app, opens a photo in the
# way the Finder does and takes pictures of the window.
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
for n in 1 2 3 4 5 6; do
  sips -s format heic -z $((600 + n * 40)) 900 crates/app/assets/albumen-256.png --out "$folder/photos/IMG_$n.heic" >/dev/null
done
picture() {
  sleep "$2"
  screencapture -x "$pictures/$1.png" || echo "::warning::No picture could be taken"
}
open -a "$app"
picture library 8
open -a "$app" "$folder/photos/IMG_2.heic"
picture viewer 5
# Opening a file must not start a second one.
test "$(pgrep -f "$program" | wc -l)" -eq 1
osascript -e 'tell application "System Events" to tell appearance preferences to set dark mode to true' || true
picture viewer-dark 5
pkill -f "$program" || true

# Not used by default. The picture shows when that can change.
"$program" --renderer femtovg "$folder/photos/IMG_3.heic" &
picture viewer-opengl 6
kill %1 || true
"$program" --locale zh_CN &
picture library-zh 6
kill %2 || true
