#!/usr/bin/env bash
# nix-shell -p pkg-config wayland wayland-scanner wayland-protocols cairo libxkbcommon --run 'tools/build-seat-lab.sh /tmp/seat-lab'
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
xml="$(pkg-config --variable=pkgdatadir wayland-protocols)/stable/xdg-shell/xdg-shell.xml"
wayland-scanner client-header "$xml" "$d/xdg.h"
wayland-scanner private-code "$xml" "$d/xdg.c"
cc -Wall -O2 -I"$d" "$(dirname "$0")/seat-lab.c" "$d/xdg.c" \
    $(pkg-config --cflags --libs wayland-client cairo xkbcommon) -o "${1:-seat-lab}"
