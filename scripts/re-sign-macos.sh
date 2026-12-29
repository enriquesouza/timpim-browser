#!/bin/zsh
# Fork (alugue-main): re-sign macOS binaries after GStreamer packaging.
#
# Why: install_name_tool rewrites invalidate the code signature, and macOS
# SIGKILLs any process that loads a binary/dylib with a broken one. The Python
# packaging step cannot do this itself (repo policy scanner blocks subprocess
# additions there), so it is a post-build step.
#
# Usage: after any `./mach build [--release]` that packaged GStreamer dylibs:
#   ./scripts/re-sign-macos.sh            # re-signs both debug and release
#   ./scripts/re-sign-macos.sh release    # only release
set -u
cd "$(dirname "$0")/.." || exit 2

SIGN_DIR() {
  local dir="target/$1"
  [ -f "$dir/servoshell" ] || return 0
  # Only needed when packaging happened (dylibs present).
  [ -d "$dir/lib" ] || return 0
  /usr/bin/codesign --force --sign - "$dir/servoshell" || return 1
  local count=0
  for f in "$dir"/lib/*.dylib; do
    [ -e "$f" ] || continue
    /usr/bin/codesign --force --sign - "$f" || return 1
    count=$((count + 1))
  done
  /usr/bin/codesign --verify --strict "$dir/servoshell" || return 1
  echo "re-signed $dir/servoshell + $count dylibs"
}

if [ "${1:-both}" = "release" ]; then
  SIGN_DIR release || exit 1
elif [ "${1:-both}" = "debug" ]; then
  SIGN_DIR debug || exit 1
else
  SIGN_DIR debug || exit 1
  SIGN_DIR release || exit 1
fi
echo "OK"
