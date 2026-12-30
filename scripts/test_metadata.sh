#!/usr/bin/env bash
# Standalone consumers, without compiling Albumen or any UI/database crates.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --locked -p albumen-metadata -p albumen-metadata-ffi
cargo test --locked -p albumen-metadata -p albumen-metadata-ffi
out="$(mktemp -d)"
trap 'chmod -R u+w "$out" 2>/dev/null || true; rm -rf "$out"' EXIT
lib="$(cd "${CARGO_TARGET_DIR:-target}/release" && pwd)"
headers=crates/metadata-ffi/include
cargo tree --locked -p albumen-metadata-ffi -e normal --prefix none > "$out/deps"
if grep -E '^(albumen-(db|app|core-api|platform-)|slint |rusqlite )' "$out/deps"; then
    echo 'Unexpected dependency in metadata library' >&2
    exit 1
fi
test -s "$lib/libalbumen_metadata.rlib"
test -s "$lib/libalbumen_metadata_ffi.rlib"
if command -v cygpath >/dev/null && test -s "$lib/albumen_metadata_ffi.dll.lib"; then
    powershell.exe -NoProfile -File scripts/test_metadata_windows.ps1 \
        -OutputDir "$(cygpath -w "$out")" -LibraryDir "$(cygpath -w "$lib")"
    exit $?
fi
python3 scripts/check_picture.py create "$out/sample.png" 0
python3 scripts/make_fixtures.py --out "$out/fixtures" --count 1
cp "$out/fixtures/extras/corrupt-truncated.jpg" "$out/truncated.jpg"
mkdir "$out/ro"
cp "$out/sample.png" "$out/ro/locked.png"
chmod 0444 "$out/ro/locked.png"
chmod 0555 "$out/ro"
cc -std=c99 -pedantic -Wall -Wextra -Werror -I"$headers" scripts/metadata_abi.c \
    -L"$lib" -Wl,-rpath,"$lib" -lalbumen_metadata_ffi -o "$out/c-reader"
c++ -std=c++17 -pedantic -Wall -Wextra -Werror -I"$headers" scripts/metadata_abi.cpp \
    "$lib/libalbumen_metadata_ffi.a" -ldl -lpthread -lm -o "$out/cpp-editor"
"$out/c-reader" "$out/sample.png" "$out/truncated.jpg" "$out/ro/locked.png"
"$out/cpp-editor" "$out/sample.png" "$out/truncated.jpg" "$out/ro/locked.png"
echo "Metadata C99 dynamic and C++17 static consumers passed"
