#!/usr/bin/env bash

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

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
set -o errexit
set -o nounset
set -o pipefail

cd "$(dirname "${0}")/.."

# Re-sign the servoshell binary and any packaged GStreamer dylibs in target/<profile>.
# Only needed when packaging happened (a lib/ dir with dylibs exists).
SIGN_DIR() {
  local dir="target/${1}"
  if [[ ! -f "${dir}/servoshell" ]]; then
    return 0
  fi
  if [[ ! -d "${dir}/lib" ]]; then
    return 0
  fi
  /usr/bin/codesign --force --sign - "${dir}/servoshell"
  local count=0
  for f in "${dir}"/lib/*.dylib; do
    if [[ -e "${f}" ]]; then
      /usr/bin/codesign --force --sign - "${f}"
      count=$((count + 1))
    fi
  done
  /usr/bin/codesign --verify --strict "${dir}/servoshell"
  echo "re-signed ${dir}/servoshell + ${count} dylibs"
}

if [[ "${1:-both}" == "release" ]]; then
  SIGN_DIR "release"
elif [[ "${1:-both}" == "debug" ]]; then
  SIGN_DIR "debug"
else
  SIGN_DIR "debug"
  SIGN_DIR "release"
fi
echo "OK"
