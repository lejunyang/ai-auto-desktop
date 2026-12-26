#!/usr/bin/env bash
# aad on WebKitGTK pages while a simulated person keeps typing in another
# window; see harness.py. Private Xvfb, session bus, AT-SPI bus and
# XDG_RUNTIME_DIR; serialized with other GUI checks by /tmp/aad-study-gui.lock.
# Needs xvfb openbox xdotool dbus at-spi2-core python3-gi libwebkit2gtk-4.1-dev,
# and MiniBrowser for the second host.
# Usage: run.sh [aad] [out-dir] [display] [hosts]
#   defaults: target/debug/aad, a new temporary directory, :297, host,mini
set -euo pipefail
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
root=$(cd "$here/../../.." && pwd -P)
aad=$(realpath "${1:-$root/target/debug/aad}")
out=$(realpath -m "${2:-$(mktemp -d /tmp/aad-webkit-interference.XXXXXX)}")
helper=${AAD_LINUX_XTEST_HELPER:-$(dirname "$aad")/x11_xtest_helper}
mkdir -p "$out"
# The AT-SPI bus launcher puts its socket under XDG_RUNTIME_DIR; keep it private.
runtime=$(mktemp -d /tmp/aad-webkit-interference-runtime.XXXXXX)
chmod 0700 "$runtime"
# MiniBrowser starts xdg-document-portal on the private bus, which mounts
# $runtime/doc until it exits with the bus.
cleanup() {
  fusermount3 -uz "$runtime/doc" 2>/dev/null || fusermount -uz "$runtime/doc" 2>/dev/null || true
  rm -rf -- "$runtime" 2>/dev/null || true
}
trap cleanup EXIT
echo "evidence: $out"
flock -w 3600 /tmp/aad-study-gui.lock env -i HOME="$HOME" PATH=/usr/bin:/bin LANG=C.UTF-8 \
  XDG_RUNTIME_DIR="$runtime" AAD_LINUX_XTEST_HELPER="$helper" PYTHONUNBUFFERED=1 \
  dbus-run-session -- /usr/bin/python3 "$here/harness.py" "$aad" "$out" "${3:-:297}" "${4:-host,mini}"
