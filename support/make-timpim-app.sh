#!/bin/sh
# Fork (timpim): assemble timpim.app from a `timpim`-profile build
# (falling back to a plain release build when that is what exists).
#
# Usage: support/make-timpim-app.sh [destination-dir]      (default: ~/Applications)
#
# The bundle carries its own executable name, Info.plist and icon, so the Dock, the menu bar
# and the permission prompts all say "timpim" while the Cargo binary keeps its upstream name.
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${1:-$HOME/Applications}"
app="$dest/timpim.app"
binary="$root/target/timpim/servoshell"
if [ ! -x "$binary" ]; then
	binary="$root/target/release/servoshell"
fi

if [ ! -x "$binary" ]; then
	echo "missing $binary — run ./mach build --profile timpim -- -p servoshell first" >&2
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
# The version comes from the binary (read above), so the bundle and `--version`
# cannot disagree whatever number the source plist carries.
awk -v version="$version" '
	/<key>CFBundleShortVersionString<\/key>/ { short = 1 }
	short && /<string>/ { sub(/<string>[^<]*<\/string>/, "<string>" version "</string>"); short = 0 }
	/<key>CFBundleGetInfoString<\/key>/ { info = 1 }
	info && /<string>timpim / { sub(/timpim [0-9][0-9.]*/, "timpim " version); info = 0 }
	{ print }
' "$root/support/timpim-app-Info.plist" >"$app/Contents/Info.plist"
printf 'APPL????' >"$app/Contents/PkgInfo"
touch "$app"

# Sign with a stable identity when one is available. Ad-hoc signing keys the
# signature to the binary's own hash, so every rebuild looked like a brand-new
# application to the login Keychain and re-prompted for the password vault key;
# a certificate-backed identity keeps "Always Allow" across rebuilds.
identity="${TIMPIM_CODESIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
	identity="$(security find-identity -v -p codesigning 2>/dev/null \
		| sed -n 's/.*"\(Developer ID Application:.*\)"/\1/p' | head -n 1)"
fi
if [ -n "$identity" ]; then
	codesign --force --deep --timestamp=none --identifier app.timpim.browser \
		--sign "$identity" "$app"
else
	codesign --force --deep --identifier app.timpim.browser --sign - "$app"
	identity="ad-hoc"
fi
echo "signed: $identity"

echo "$app  ($version)"
