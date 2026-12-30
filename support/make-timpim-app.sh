#!/bin/sh
# Fork (timpim): assemble timpim.app from a release build.
#
# Usage: support/make-timpim-app.sh [destination-dir]      (default: ~/Applications)
#
# The bundle carries its own executable name, Info.plist and icon, so the Dock, the menu bar
# and the permission prompts all say "timpim" while the Cargo binary keeps its upstream name.
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${1:-$HOME/Applications}"
app="$dest/timpim.app"
binary="$root/target/release/servoshell"

if [ ! -x "$binary" ]; then
	echo "missing $binary — run ./mach build --release -- -p servoshell first" >&2
	exit 1
fi

version="$("$binary" --version 2>/dev/null | sed -n 's/^Version: timpim \([0-9.]*\).*/\1/p')"
if [ -z "$version" ]; then
	echo "could not read the timpim version from $binary" >&2
	exit 1
fi

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
ditto "$binary" "$app/Contents/MacOS/timpim"
ditto "$root/resources" "$app/Contents/Resources"
sed "s|<string>0.1.0</string>|<string>$version</string>|" \
	"$root/support/timpim-app-Info.plist" >"$app/Contents/Info.plist"
printf 'APPL????' >"$app/Contents/PkgInfo"
touch "$app"

echo "$app  ($version)"
