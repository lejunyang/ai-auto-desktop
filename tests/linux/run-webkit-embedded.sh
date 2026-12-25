#!/usr/bin/env bash
# WebKitGTK embedded page through the real `aad` CLI: the page and iframe
# controls under WebKitGTK's AtkSocket must be observed completely, located,
# and invoked with an effect the page itself reports, without crashing the
# web process. Runs in a private Xvfb + D-Bus + AT-SPI session.
# Needs xvfb xauth dbus-x11 at-spi2-core xfwm4 jq libwebkit2gtk-4.1-dev.
# Usage: tests/linux/run-webkit-embedded.sh [path/to/aad]  (default target/debug/aad)
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd -P)
cd "$root"

if [ "${1:-}" = --inside-session ]; then
  unset NO_AT_BRIDGE AT_SPI_BUS_ADDRESS
  xfwm4 --compositor=off >"$work/xfwm4.out" 2>&1 &
  wm_pid=$!
  "$work/webkit-fixture" "file://$root/tests/linux/webkit_embedded_page.html" \
    >"$work/page.log" 2>"$work/fixture.err" &
  fixture_pid=$!
  trap 'kill "$fixture_pid" "$wm_pid" 2>/dev/null || true' EXIT
  trap 'printf "webkit fixture failed at line %s: %s\n" "$LINENO" "$BASH_COMMAND" >&2; sed "s/^/page: /" "$work/page.log" >&2' ERR
  for _ in $(seq 1 100); do grep -q loaded "$work/page.log" && break; sleep 0.1; done
  grep -q loaded "$work/page.log"
  resource=
  for _ in $(seq 1 100); do
    resource=$("$AAD" apps --compact | jq -r --argjson pid "$fixture_pid" \
      '.apps[] | select(.metadata.process_id == $pid) | .resource_id')
    [ -n "$resource" ] && break
    sleep 0.1
  done
  [ -n "$resource" ]
  expect_event() {
    for _ in $(seq 1 50); do grep -qx "$1" "$work/page.log" && return 0; sleep 0.1; done
    return 1
  }
  "$AAD" snapshot "$resource" --max-nodes 2000 --compact >"$work/snapshot.json"
  jq -e '.truncated == false and .truncation_reasons == []' "$work/snapshot.json" >/dev/null
  for name in 'Trial Button' 'Trial Table' 'Frame Button'; do
    jq -e --arg name "$name" '[.nodes[] | select(.name == $name)] | length == 1' \
      "$work/snapshot.json" >/dev/null
  done
  "$AAD" find "$resource" --name 'Frame Button' --max-nodes 2000 --compact >/dev/null
  # Web page buttons carry the role name every other toolkit's buttons have.
  "$AAD" find "$resource" --role push_button --name 'Trial Button' --max-nodes 2000 \
    --compact >/dev/null
  "$AAD" do invoke "$resource" --name 'Frame Button' --max-nodes 2000 --compact >/dev/null
  expect_event 'click frame button isTrusted=true'
  "$AAD" do invoke "$resource" --name 'Trial Check' --max-nodes 2000 --compact >/dev/null
  expect_event 'change checkbox checked=true'
  # WebKitGTK exposes no EditableText: fill is refused before anything is sent.
  if "$AAD" do fill "$resource" --name 'Trial Input' --value changed --max-nodes 2000 \
    --compact >"$work/fill.json"; then
    exit 1
  fi
  jq -e '.error.code == "CONTROL.ACTION_UNSUPPORTED" and .error.effect == "not_applied"' \
    "$work/fill.json" >/dev/null
  ! grep -q web-process-terminated "$work/page.log"
  echo "WebKit embedded page: complete observation, iframe invoke and refusals verified"
  exit 0
fi

AAD=$(realpath "${1:-target/debug/aad}")
work=$(mktemp -d)
chmod 0700 "$work"
gcc -O2 -Wall -Wextra -Werror tests/linux/webkit_embedded_fixture.c -o "$work/webkit-fixture" \
  $(pkg-config --cflags --libs webkit2gtk-4.1)

display_number=${AAD_WEBKIT_DISPLAY:-111}
authority="$work/Xauthority"
: >"$authority"
xauth -f "$authority" add ":$display_number" . "$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
Xvfb ":$display_number" -screen 0 1280x900x24 -auth "$authority" -nolisten tcp \
  >"$work/xvfb.out" 2>&1 &
xvfb_pid=$!
cleanup() {
  kill "$xvfb_pid" 2>/dev/null || true
  rm -rf -- "$work"
}
trap cleanup EXIT HUP INT TERM
for _ in $(seq 1 50); do
  [ -S "/tmp/.X11-unix/X$display_number" ] && break
  sleep 0.1
done

export AAD work
export DISPLAY=":$display_number" XAUTHORITY="$authority" XDG_SESSION_TYPE=x11
# The AT-SPI bus launcher puts its socket under XDG_RUNTIME_DIR; keep it private.
export XDG_RUNTIME_DIR="$work"
unset WAYLAND_DISPLAY
dbus-run-session -- "$0" --inside-session
