# timpim

**timpim** is a web browser built on the [Servo engine](https://servo.org).
It is an independent fork of [servo/servo](https://github.com/servo/servo),
kept by Enrique Souza, and it is the browser he uses every day. It is a work
in progress: a great many sites work, others do not, and the gaps are listed
below.

- [What it changes](#what-it-changes)
- [What is missing](#what-is-missing)
- [Building](#building)
- [Tests](#tests)
- [Relationship with Servo](#relationship-with-servo)

## What it changes

- **A guard for the local network.** A page on the public web cannot connect
  to a local, private or reserved address: not over HTTP, not over a WebSocket,
  and not through the HTTP cache. The user's own navigation and pages that are
  themselves local can. The rules live in `components/lan_guard`, stated twice
  and checked one against the other, with fuzz targets under `fuzz/` and proofs
  with Kani and Lean 4 under `proofs/`.
- **IndexedDB.** Indexes answer `get`, `getKey`, `getAll`, `getAllKeys` and
  `count`; a string key is ordered by its UTF-16 code units, as the
  specification says; a database can be deleted and created again with the
  same keys.
- **Storage on redb.** The five SQLite databases — the HTTP disk cache
  (`cache.redb`; its pref is off by default), the password vault
  (`password-vault.redb`), WebStorage (`webstorage.redb` per origin), the
  client-storage registry (`reg.redb`) and IndexedDB (`indexeddb.redb` per
  origin) — run on redb 5.0.1, a pure-Rust store. Each engine migrates the
  legacy SQLite file once on first open and leaves the old file untouched
  beside it; for the vault, WebStorage, IndexedDB and the registry a
  failed migration returns an error instead of opening an empty database
  (the disk cache, refetchable, logs the failure and starts empty). Tests:
  passwords 11/11, disk_cache 6/6, servo-storage 62/62 (combined run:
  553 passed, 1 skipped). `rusqlite` remains in the build as the legacy
  reader the migration uses, and
  `sea-query`/`vedro-sql`/`vedro-sqlite` remain in the dependency graph
  until the final cutover.
- **CSS.** `-webkit-line-clamp` clamps, `text-overflow: ellipsis` shows its
  ellipsis, and an inline SVG takes the page's `color`, `visibility` and
  `opacity`. Stylo is vendored under `third_party/stylo` for the first.
- **Tabs.** A tab hidden for a minute is discarded and its memory given back
  to the system; it loads again when it is shown. The back/forward cache
  keeps two history entries (older ones reload), and the allocator is asked
  for freed pages a few seconds after every load: after five heavy pages and
  a return to `about:blank`, the process settles at 821 MB instead of
  1,876 MB (measured 01/01/2027).
- **Media.** Media Source Extensions play and seek, and audio reaches the
  speakers on macOS.
- **The Rust media paths are on by default** (266d919c127, 30/12/2026).
  `decodeAudioData` decodes with Symphonia. WebAudio realtime output plays
  through the cpal sink: measured against GStreamer (the context runs the
  same time and nothing reaches the GStreamer sink), but nobody has heard
  the result yet — the proof by ear is pending. Media devices are
  enumerated in Rust first: measured equal to the GStreamer monitor (5
  devices, the same names). On macOS the camera list itself now comes from
  AVFoundation in Rust as well — built-in, USB and Continuity cameras,
  without opening a capture session or asking for camera access; other
  systems still take video devices from GStreamer. Camera and microphone
  capture goes through AVFoundation on macOS; it compiles, and the capture
  itself has not been exercised yet, because it waits on the macOS
  permission prompt. A WebRTC backend with the str0m engine compiled in is
  on by default too, but pages do not see WebRTC: `dom_webrtc_enabled` is
  off, and the sketch loads data channels only, no audio or video.
- **A Rust video player, behind a preference** (01/01/2027). Progressive
  MP4 (H.264 + AAC-LC) can play without GStreamer: `servo-media-demux`
  parses faststart files incrementally (the `moov` in the prefix, samples
  as their bytes arrive, with the avcC and AAC AudioSpecificConfig codec
  configs), a VideoToolbox decoder hands back packed BGRA frames (5 tests
  over 3 real H.264 fixtures), and `RustPlayer` runs the demux, Symphonia
  audio decode, cpal output and a Rust A/V clock. Anything outside that
  subset — VP9, Opus, WebM, fragmented MP4, HEVC, DRM, files over 32 MiB,
  a `moov` past the first 4 MiB, no supported video track, or an
  unsupported audio codec — falls back to GStreamer, replaying the bytes
  already buffered. The pref `media_rust_player_enabled` is off by
  default. Measured on the video probe with `test-1s.mp4`: 1.21 s
  against GStreamer's 1.32 s without seek, and 0.72 s against 0.79 s
  with seek. `movie_5.mp4` (moov at the end) is still in validation — it
  hit a panic in the Speex resampler, under correction. Demux tests
  15/15, media-gstreamer 35/35.
- **Service Worker and Cache API.** On by default (266d919c127,
  30/12/2026) and measured on real sites, on versus off: YouTube,
  Facebook, Instagram and x.com load the same — none of them registers a
  worker on the public page; Excalidraw's Workbox worker registers,
  activates and controls the second visit with the page intact; the 506
  video and Media Source tests are unchanged (463 pass, the same 43
  failures). Two crashes in the worker's fetch path were fixed first: a
  run went from 35 crashes to 1. `caches.match` is one operation on the
  storage thread, which opens no cache and so cannot create one or race
  a `caches.delete()` (31/12/2026): its 11 subtests pass in all four
  contexts (window, worker, shared worker, service worker), and a
  storage test pins that a match never leaves a cache behind. In the
  Cache API, 92 subtests pass where the upstream registry expects
  failure.
- **`document.getAnimations()` and `element.getAnimations()`** exist
  and answer an empty list (947f8f36155). x.com calls the first more
  than 300 times per page load; there is no animation engine behind
  these methods yet.
- **Animations out of sight are not painted on every frame**
  (ecd571ca215, 31/12/2026). A page with 300 looping placeholders below
  the viewport cost 49% of a core before, 1% after; with six spinners
  in sight, 51% before and 15% after. In the four portals measured that
  evening: alugue.io 48–53% → 39%, UOL 50–60% → 34%, Terra 57–100% →
  26%, CNN 50–61% → 43%. Their clock and their events keep going, and
  `getComputedStyle()` sees the animation at the current time.
- **An aborted parser stops in the middle of `document.write()`**
  (3b2ff53b368, 31/12/2026). Custom element reactions run while the
  written text is tokenized; one that calls `document.open()` aborted
  the parser with text still queued, and the page crashed on UOL
  (1 load in 3) or on any page doing the same. The rest of the
  aborted text is now dropped, as the HTML standard asks; a regression
  test covers it.
- **A request the server refused with HTTP/2 `GOAWAY` is sent again**
  (8a446aa15a3, 31/12/2026). terra.com.br failed six requests per load
  this way; the request was not read, so sending it again is safe. A
  request with a body is still not repeated.
- **`<picture><source type="image/jxl">`** picks the JPEG XL source
  (ae42a19ef48); decoding itself is still partial (see below).
- **Canvas 2D on the GPU** draws a stroke's outline the way the CPU
  backend does, which fixed the five strokes that left a hole inside a
  shape (594fa5de09e); one test keeps a one-unit difference on an edge
  pixel.
- **WebGL** keeps its context across resizes.
- **On macOS**, `system-ui` is San Francisco.

The product calls itself `timpim` (`app.timpim.browser`) and keeps its profile
apart from Servo's. The current version is 0.2.0, and the user agent says
`timpim/0.2.0` (30/12/2026, build `b8fec07a00c`). Its home page is
<https://enriquesouza.github.io/timpim/>.

## What is missing

The author holds the browser to the most demanding sites, and it is not there
yet. Known gaps, among others:

- Service Worker and Cache API are in, but not finished. The whole
  `/service-workers/` suite, measured on 31/12/2026: 342 tests, 252 end
  as expected; 74 time out, 12 end in a cleanup error, and one
  (`activation.https.html`) crashed, as it does now and then, without a
  stack. Of the 3239 subtests, 300 fail, time out or never run where
  success is expected; 393 pass where the upstream registry expects a
  failure. Against the run of 30/12/2026, 70 subtests pass that did not
  and 2 do not (`referrer-policy-header.https.html`: the referrer a
  redirected navigation leaves on the document is empty; it also fails
  with the 0.2.0 binary of that night, and the cause is not isolated).
  The causes of the timeouts were read in the code and are listed in
  the roadmap. `getRegistrations()` exists (003987d0160) and passes 5
  of its 6 subtests;
- no Web Animations beyond the shell above;
- vscode.dev answers "The request is blocked", with or without a
  Service Worker;
- CSS that the layout does not implement yet: counters, multiple columns,
  container queries, `mask-image`;
- one process for every tab; the multiprocess mode of Servo exists but is off;
- built and tried on macOS on Apple Silicon only.

## Building

The prerequisites are Servo's: see [Getting the Code][getting] and
[Building Servo][building] in the Servo Book. Then:

```sh
./mach build --profile timpim -- -p servoshell   # the engine, speed profile (thin LTO, stripped)
support/make-timpim-app.sh                # assembles timpim.app under ~/Applications
```

## Tests

```sh
./mach test-unit
./mach test-wpt --release tests/wpt/mozilla/tests/mozilla/timpim   # the fork's own tests

cd fuzz && cargo +nightly fuzz run address -- -max_total_time=120  # likewise host and decision
cd proofs/kani && cargo kani && cargo kani --features names
cd proofs/lean && lake build
```

## Relationship with Servo

timpim is not affiliated with the Servo project, nor endorsed by it. It is a
fork: every file keeps its license notice, and the whole is under the
Mozilla Public License 2.0, as Servo is.

The code of this fork was written with the help of AI tools. The Servo
project does not accept such contributions, and nothing from here is submitted
to it.

Development happens on the branch `timpim/rust-gpu-media`, ahead of the
repository's default branch `alugue-main`; `main` is Servo's.

[getting]: https://book.servo.org/building/getting-the-code.html
[building]: https://book.servo.org/building/building.html
