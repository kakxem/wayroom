#!/usr/bin/env bash
# Requires foot, ffmpeg, ffprobe and a working EGL renderer.
set -euo pipefail
export XDG_RUNTIME_DIR=$(mktemp -d)
unset WAYLAND_DISPLAY DISPLAY WAYROOM_SOCKET
cleanup() {
  wayroom session stop smoke || true
  wayroom session stop other || true
  rm -rf -- "$XDG_RUNTIME_DIR"
}
trap cleanup EXIT
smoke_session() { wayroom --session smoke "$@"; }
smoke_session spawn -- true
smoke_session status | grep 'lazy(idle)'
smoke_session spawn -- foot sh
smoke_session wait --app-id foot
wayroom session create other
wayroom --session other status | grep '"windows": \[\]'
wayroom session list | grep smoke
smoke_session record 1 --encoder cpu --duration 2 -o "$XDG_RUNTIME_DIR/test.mp4" &
recorder=$!
sleep 0.5
smoke_session act 1 - --capture "$XDG_RUNTIME_DIR/test.png" <<'JSON'
[{"action":"type","text":"echo hello","submit":true},{"action":"wait","ms":100}]
JSON
wait "$recorder"
test -s "$XDG_RUNTIME_DIR/test.png"
ffprobe -v error -show_entries stream=codec_name "$XDG_RUNTIME_DIR/test.mp4" | grep h264
smoke_session close 1
