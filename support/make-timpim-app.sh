#!/bin/sh
# Fork (timpim): assemble timpim.app from a `timpim`-profile build
# (falling back to a plain release build when that is what exists).
#
# Usage: support/make-timpim-app.sh [--notarize] [--dmg] [destination-dir]
#        (default destination-dir: ~/Applications)
#
# Options:
#   --notarize   Submit timpim.app (and .dmg when --dmg is set) to Apple
#                notarytool using keychain profile
#                "${TIMPIM_NOTARY_PROFILE:-timpim-notary}" and staple the ticket.
#   --dmg        Also create a compressed UDZO installer disk image
#                (timpim-<version>.dmg) with an Applications symlink.
#
# The bundle carries its own executable name, Info.plist and icon, so the Dock, the menu bar
# and the permission prompts all say "timpim" while the Cargo binary keeps its upstream name.
set -eu

notarize=0
make_dmg=0
dest=""
while [ "$#" -gt 0 ]; do
	case "$1" in
		--notarize)
			notarize=1
			;;
		--dmg)
			make_dmg=1
			;;
		-h|--help)
			echo "Usage: $0 [--notarize] [--dmg] [destination-dir]"
			exit 0
			;;
		--)
			shift
			if [ "$#" -gt 0 ]; then
				if [ -n "$dest" ]; then
					echo "unexpected extra argument: $1" >&2
					exit 1
				fi
				dest="$1"
				shift
			fi
			if [ "$#" -gt 0 ]; then
				echo "unexpected extra argument: $1" >&2
				exit 1
			fi
			break
			;;
		-*)
			echo "unknown option: $1" >&2
			echo "Usage: $0 [--notarize] [--dmg] [destination-dir]" >&2
			exit 1
			;;
		*)
			if [ -n "$dest" ]; then
				echo "unexpected extra argument: $1" >&2
				exit 1
			fi
			dest="$1"
			;;
	esac
	shift
done

root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${dest:-$HOME/Applications}"
case "$dest" in
	-*) dest="./$dest" ;;
esac
app="$dest/timpim.app"
entitlements="$root/support/macos/Servo.entitlements"
binary="$root/target/timpim/servoshell"
if [ ! -x "$binary" ]; then
	binary="$root/target/release/servoshell"
fi

if [ ! -x "$binary" ]; then
	echo "missing $binary — run ./mach build --profile timpim -- -p servoshell first" >&2
	exit 1
fi

if [ ! -f "$entitlements" ]; then
	echo "missing entitlements file: $entitlements" >&2
	exit 1
fi

version="$("$binary" --version 2>/dev/null | sed -n 's/^Version: timpim \([0-9][0-9.]*\).*/\1/p')"
if [ -z "$version" ]; then
	echo "could not read the timpim version from $binary" >&2
	exit 1
fi

# Resolve and validate the signing identity before touching the destination.
# An explicit identity must be a Developer ID Application certificate. Ad-hoc
# signing is available only when no identity is supplied and TIMPIM_LOCAL=1.
identity="${TIMPIM_CODESIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
	identity="$(security find-identity -v -p codesigning 2>/dev/null \
		| sed -n 's/.*"\(Developer ID Application:.*\)"/\1/p' | head -n 1)"
fi
signed_with_dev_id=0
if [ -n "$identity" ]; then
	case "$identity" in
		"Developer ID Application:"?*)
			;;
		*)
			echo "codesigning identity must be Developer ID Application" >&2
			exit 1
			;;
	esac
	if ! identities="$(security find-identity -v -p codesigning 2>/dev/null)"; then
		echo "could not confirm the explicit codesigning identity" >&2
		exit 1
	fi
	case "$identities" in
		*"\"$identity\""*) ;;
		*)
			echo "explicit codesigning identity not found: $identity" >&2
			exit 1
			;;
	esac
	signed_with_dev_id=1
elif [ "${TIMPIM_LOCAL:-0}" != "1" ]; then
	echo "Developer ID Application identity required for distribution; set TIMPIM_LOCAL=1 only for local use" >&2
	exit 1
fi

if [ "$notarize" -eq 1 ] && [ "$signed_with_dev_id" -ne 1 ]; then
	echo "--notarize requires a Developer ID Application signing identity (cannot notarize ad-hoc builds)" >&2
	exit 1
fi

# Build and sign beside the destination, then replace the old bundle only after
# signing (and optional notarization / DMG packaging) succeeds. A failed build,
# codesign, or notarization therefore cannot leave an unsigned timpim.app at
# the destination.
mkdir -p "$dest"
staging="$(mktemp -d "$dest/.timpim-staging.XXXXXX")"
staged_app="$staging/timpim.app"
backup_dir=""
backup=""
committed=0
cleanup() {
	status=$?
	if [ "$committed" -eq 0 ] && [ -n "$backup" ] && { [ -e "$backup" ] || [ -L "$backup" ]; }; then
		if [ -e "$app" ] || [ -L "$app" ]; then
			mv "$app" "$staging/failed.app" || {
				echo "could not set aside incomplete replacement; previous bundle is at $backup" >&2
				rm -rf "$staging"
				exit "$status"
			}
		fi
		mv "$backup" "$app" || {
			echo "could not restore $app; previous bundle remains at $backup" >&2
			rm -rf "$staging"
			exit "$status"
		}
	fi
	rm -rf "$staging"
	if [ "$committed" -eq 1 ] || [ -z "$backup" ] || { [ ! -e "$backup" ] && [ ! -L "$backup" ]; }; then
		[ -z "$backup_dir" ] || rm -rf "$backup_dir"
	fi
	exit "$status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

mkdir -p "$staged_app/Contents/MacOS" "$staged_app/Contents/Resources"
ditto "$binary" "$staged_app/Contents/MacOS/timpim"
ditto "$root/resources" "$staged_app/Contents/Resources"
# The version comes from the binary (read above), so the bundle and `--version`
# cannot disagree whatever number the source plist carries.
awk -v version="$version" '
	/<key>CFBundleShortVersionString<\/key>/ { short = 1 }
	short && /<string>/ { sub(/<string>[^<]*<\/string>/, "<string>" version "</string>"); short = 0 }
	/<key>CFBundleGetInfoString<\/key>/ { info = 1 }
	info && /<string>timpim / { sub(/timpim [0-9][0-9.]*/, "timpim " version); info = 0 }
	{ print }
' "$root/support/timpim-app-Info.plist" >"$staged_app/Contents/Info.plist"
printf 'APPL????' >"$staged_app/Contents/PkgInfo"
touch "$staged_app"

# Sign inside-out without deprecated `--deep`: inner executable first, then the
# outer bundle. Hardened Runtime (`--options runtime`) MUST carry Servo's JIT
# entitlements (`com.apple.security.cs.allow-jit` and
# `com.apple.security.cs.allow-unsigned-executable-memory`), or SpiderMonkey
# crashes immediately on Apple Silicon.
#
# Sign with a stable identity when one is available. Ad-hoc signing keys the
# signature to the binary's own hash, so every rebuild looked like a brand-new
# application to the login Keychain and re-prompted for the password vault key;
# a certificate-backed identity keeps "Always Allow" across rebuilds.
if [ "$signed_with_dev_id" -eq 1 ]; then
	codesign --force --options runtime --timestamp \
		--entitlements "$entitlements" \
		--identifier app.timpim.browser \
		--sign "$identity" "$staged_app/Contents/MacOS/timpim"
	codesign --force --options runtime --timestamp \
		--entitlements "$entitlements" \
		--identifier app.timpim.browser \
		--sign "$identity" "$staged_app"
elif [ "${TIMPIM_LOCAL:-0}" = "1" ]; then
	codesign --force --entitlements "$entitlements" \
		--identifier app.timpim.browser \
		--sign - "$staged_app/Contents/MacOS/timpim"
	codesign --force --entitlements "$entitlements" \
		--identifier app.timpim.browser \
		--sign - "$staged_app"
	identity="ad-hoc"
else
	echo "ad-hoc signing requires TIMPIM_LOCAL=1" >&2
	exit 1
fi
codesign --verify --deep --strict "$staged_app"

notary_profile="${TIMPIM_NOTARY_PROFILE:-timpim-notary}"
if [ "$notarize" -eq 1 ]; then
	notary_zip="$staging/timpim-$version.zip"
	ditto -c -k --keepParent "$staged_app" "$notary_zip"
	xcrun notarytool submit "$notary_zip" \
		--keychain-profile "$notary_profile" \
		--wait
	xcrun stapler staple "$staged_app"
	xcrun stapler validate "$staged_app"
fi

dmg_path=""
staged_dmg=""
if [ "$make_dmg" -eq 1 ]; then
	dmg_root="$staging/dmg-root"
	staged_dmg="$staging/timpim-$version.dmg"
	dmg_path="$dest/timpim-$version.dmg"
	mkdir -p "$dmg_root"
	ditto "$staged_app" "$dmg_root/timpim.app"
	ln -s /Applications "$dmg_root/Applications"
	hdiutil create -volname "timpim $version" \
		-srcfolder "$dmg_root" \
		-ov -format UDZO \
		"$staged_dmg"
	if [ "$signed_with_dev_id" -eq 1 ]; then
		codesign --force --timestamp --sign "$identity" "$staged_dmg"
	fi
	if [ "$notarize" -eq 1 ]; then
		xcrun notarytool submit "$staged_dmg" \
			--keychain-profile "$notary_profile" \
			--wait
		xcrun stapler staple "$staged_dmg"
		xcrun stapler validate "$staged_dmg"
	fi
fi

# Keep the previous bundle in a separate backup until the new bundle is in place.
if [ -e "$app" ] || [ -L "$app" ]; then
	backup_dir="$(mktemp -d "$dest/.timpim-backup.XXXXXX")"
	backup="$backup_dir/timpim.app"
	mv "$app" "$backup"
fi
if mv "$staged_app" "$app"; then
	committed=1
else
	exit 1
fi
if [ "$make_dmg" -eq 1 ]; then
	mv -f "$staged_dmg" "$dmg_path"
fi
if [ -n "$backup_dir" ]; then
	rm -rf "$backup_dir"
fi
rm -rf "$staging"
trap - EXIT HUP INT TERM

echo "signed: $identity"
if [ "$notarize" -eq 1 ]; then
	echo "notarized: $notary_profile"
fi
echo "$app  ($version)"
if [ "$make_dmg" -eq 1 ]; then
	echo "$dmg_path"
fi
