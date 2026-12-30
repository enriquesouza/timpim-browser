# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
import ast
import os.path
import sys

from servo.platform.build_target import BuildTarget  # noqa: E402

GSTREAMER_BASE_LIBS = [
    # gstreamer
    "gstbase",
    "gstcontroller",
    "gstnet",
    "gstreamer",
    # gst-plugins-base
    "gstapp",
    "gstaudio",
    "gstfft",
    "gstgl",
    "gstpbutils",
    "gstplay",
    "gstriff",
    "gstrtp",
    "gstrtsp",
    "gstsctp",
    "gstsdp",
    "gsttag",
    "gstvideo",
    # gst-plugins-bad
    "gstcodecparsers",
    "gstplayer",
    "gstwebrtc",
    "gstwebrtcnice",
]
"""
These are the GStreamer base libraries used by both MacOS and Windows
platforms. These are distinct from GStreamer plugins, but GStreamer plugins
may have shared object dependencies on them.
"""

GSTREAMER_WIN_DEPENDENCY_LIBS = [
    "avcodec-59.dll",
    "avfilter-8.dll",
    "avformat-59.dll",
    "avutil-57.dll",
    "bz2.dll",
    "ffi-7.dll",
    "gio-2.0-0.dll",
    "glib-2.0-0.dll",
    "gmodule-2.0-0.dll",
    "gobject-2.0-0.dll",
    "graphene-1.0-0.dll",
    "intl-8.dll",
    "libcrypto-1_1-x64.dll",
    "libjpeg-8.dll",
    "libogg-0.dll",
    "libpng16-16.dll",
    "libssl-1_1-x64.dll",
    "libvorbis-0.dll",
    "libvorbisenc-2.dll",
    "libwinpthread-1.dll",
    "nice-10.dll",
    "opus-0.dll",
    "orc-0.4-0.dll",
    "pcre2-8-0.dll",
    "swresample-4.dll",
    "theora-0.dll",
    "theoradec-1.dll",
    "theoraenc-1.dll",
    "z-1.dll",
]
"""
DLLs that GStreamer ships in the Windows distribution that are necessary for
using the plugin selection that we have. This list is curated by a combination
of using `dumpbin` and the errors that appear when starting Servo.
"""

GSTREAMER_PLUGIN_LISTS_DIRECTORY = os.path.normpath(
    os.path.join(os.path.dirname(__file__), "..", "..", "components", "servo", "gstreamer_plugin_lists")
)
"""
The gstreamer plugin list is also required in libservo to initialize gstreamer, hence the file list
needs to be in the servo directory (to be packaged when publishing to crates.io).
"""


def load_plugin_libraries_from_text_file(file_name: str) -> list[str]:
    """
    Load the list of GStreamer plugins from a text file.

    The plugin list is defined in a rust `[&'static str]` format, which is compatible with python lists
    (after stripping rust comments).
    This allows us to reuse the same list from both rust and python, without needing a buildscript or
    hand-parsing rust code.
    """
    with open(os.path.join(GSTREAMER_PLUGIN_LISTS_DIRECTORY, file_name), "r") as plugin_file:
        stripped_lines = [line.strip() for line in plugin_file.readlines()]
        stripped_lines = [line for line in stripped_lines if len(line) > 0 and not line.startswith("//")]
        python_list_syntax = "\n".join(stripped_lines)
        try:
            plugin_list = ast.literal_eval(python_list_syntax)
        except SyntaxError:
            print("Malformed python list syntax in file: " + file_name, file=sys.stderr)
            raise
        if not isinstance(plugin_list, list):
            print("Expected list[str] defined in " + file_name, file=sys.stderr)
            raise TypeError(
                "Expected list[str] defined in " + file_name + ", got " + str(type(plugin_list)) + " instead"
            )
        return plugin_list


def windows_dlls() -> list[str]:
    return GSTREAMER_WIN_DEPENDENCY_LIBS + [f"{lib}-1.0-0.dll" for lib in GSTREAMER_BASE_LIBS]


def windows_plugins() -> list[str]:
    plugins = load_plugin_libraries_from_text_file("common.rs.in")
    plugins.extend(load_plugin_libraries_from_text_file("windows.rs.in"))
    return [f"{plugin}.dll" for plugin in plugins]


def package_gstreamer_dylibs(binary_path: str, library_target_directory: str, target: BuildTarget) -> bool:
    """Fork (alugue-main): GStreamer dylib packaging is DISABLED for local builds.

    Copied Homebrew dylibs break under install_name_tool (transitive dependencies
    live in multiple Cellars, so the rewrite misses some); even intact copies
    cause a DOUBLE LOAD of libgstreamer (the binary links the brew copy by
    absolute path while the plugin scan loads the packaged copy), corrupting the
    GObject type system and segfaulting the plugin scan. Local builds link
    GStreamer directly via absolute /opt/homebrew paths, and Servo's media init
    initializes GStreamer directly against the Homebrew plugin directory when
    <exe>/lib does not exist (no warning, no per-plugin fallback).

    If distribution packaging is needed later, return via a real bundling story
    (upstream PR #45152 — gstreamer-rs binary bundles via system-deps) rather
    than resurrecting this installer-copier."""
    return True
