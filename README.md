# timpim

**timpim** is a web browser built on the [Servo engine](https://servo.org).
It is an independent fork of [servo/servo](https://github.com/servo/servo),
kept by Enrique Souza, and it is the browser he uses every day. It is a work
in progress: a great many sites work, others do not, and the gaps are listed
below.

- [Feature status](#feature-status)
- [What it changes](#what-it-changes)
- [What is missing](#what-is-missing)
- [Building](#building)
- [Tests](#tests)
- [Relationship with Servo](#relationship-with-servo)

## Feature status

This table separates what has been built and measured from what landed in code
in the 02/01/2027 pure-Rust default-browser wave (and is being wired into
`servoshell` and the engine before build and test verification) and what
remains absent or off by default.

| Feature | In code | Default | Status |
|---|---|---|---|
| Local-network guard (`components/lan_guard`) | Yes | On | Built, tested, fuzzed, Kani + Lean 4 proofs |
| `redb 5.0.1` engine storage (vault, WebStorage, registry, IndexedDB, disk cache) | Yes | On (`cache.redb` off) | Built and tested (`01/01/2027`); `rusqlite` kept for one-time migration |
| Pure-Rust HTTP `zstd` (`ruzstd 0.9`) | Yes | On | Built and tested (`01/01/2027`, `dae750c1abc`); `zstd-sys` removed |
| GPU Canvas 2D (`vello_gpu`, Metal) & AVIF / partial JXL | Yes | On | Built and measured (`30–31/12/2026`); JXL wide-gamut/animation partial |
| Rust audio decode (Symphonia), cpal sink, device monitor, macOS capture | Yes | On | Built; ear test for cpal and macOS capture permission run still pending |
| Hardware video decode (`vtdec_hw` via GStreamer on macOS) | Yes | On | Built and measured; zero-copy IOSurface presentation still open |
| Pure-Rust `RustPlayer` + `servo-media-demux` (progressive MP4 H.264 + AAC-LC) | Yes | **Off** | Hardened (`19badc90aee`, `02/01/2027`), opt-in via `media_rust_player_enabled` / `about:settings`; post-hardening test run pending; GStreamer stays fallback |
| Service Worker & Cache API (+ C1–C5 fixes & panic removal) | Yes | On | Baseline measured `31/12/2026`; C1–C5 & panic fixes in code (`488df588b4f`), WPT re-run pending after Wave 2 wiring |
| Built-in pure-Rust Ad & Tracker Blocker (`components/net/adblock.rs`) | Yes | On | Wired in `http_fetch` (`5f48a6ebfa4`, `network_adblock_enabled`); cosmetic CSS & UI controls wiring in Wave 2; post-build check pending |
| Password Manager (`password-vault.redb`, `navigator.credentials`) | Yes | On | Core save/autofill/`about:passwords` built; `PasswordCredential(form)`, persistent `preventSilentAccess`, chooser API & signed-`.app` Touch ID gate in code (`77be855f231`), UI wiring in Wave 2 & signed-app verification pending |
| Private Browsing Mode (`Cmd+Shift+N`) | Partial | Opt-in window | Engine `is_private` + Constellation SW/`StorageEvent` isolation in code (`488df588b4f`); net-layer SW & `BroadcastChannel` isolation + chrome UI wiring in Wave 2; verification pending |
| Pure-Rust `redb` Bookmarks (`bookmarks.redb`) & History (`history.redb`) | Yes | Wired in Wave 2 | Standalone stores in code (`0d279348e38`); `servoshell` wiring + build/runtime verification in progress |
| Session Restore (`session.json`), Settings (`about:settings`), Auto-Updater | Yes | Wired in Wave 2 | Standalone modules in code (`e9ad37c5137`); `servoshell` wiring + build/runtime verification in progress |
| Pure-Rust Streaming Downloads Manager (`about:downloads`) | Yes | Wired in Wave 2 | Standalone manager in code (`e5d883721fb`); engine download hooks + UI wiring in Wave 2; verification pending |
| Pure-Rust MV3 Content-Script Extensions & UserScripts (`about:extensions`) | Yes | Wired in Wave 2 | Standalone runtime in code (`d247fed9510`); `servoshell` wiring + verification in progress (content scripts/CSS + basic `chrome.storage.local`/`chrome.runtime` only) |
| macOS Default Browser (`kAEGetURL`, LaunchServices, `--notarize`, `--dmg`) | Yes | Wired in Wave 2 | `url_handler.rs`, `Info.plist`, and `make-timpim-app.sh` in code (`f8516f9958f`); event-loop wiring in Wave 2; notarization requires Apple credentials |
| Pure-Rust `egui` chrome panels (`about:*`, Find `Cmd+F`, Omnibox, Print PDF `Cmd+P`, context menu) | Yes | Wired in Wave 2 | 8 panel modules in code (`292ba21b2a3`); `gui.rs`/`headed_window.rs`/`dialog.rs` wiring + build verification in progress |
| WebRTC (`str0m` backend) | Sketch | **Off** | Backend compiled in, `dom_webrtc_enabled` off; data channels only, untested against peers |
| Multiprocess mode (`-M`) | Upstream | **Off** | Single-process stays the default |
| Incremental layout | Upstream | — | Tracks upstream Servo; relayout is still full-document |
| DRM / Widevine / EME | **No** | — | Absent in upstream Servo and here |
| Pure-Rust JS engine | **No** | — | SpiderMonkey (C++) stays for JIT performance |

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
  (`cache.redb`; `network_http_disk_cache_enabled` is off by default), the
  password vault (`password-vault.redb`), WebStorage (`webstorage.redb` per
  origin), the client-storage registry (`reg.redb`) and IndexedDB
  (`indexeddb.redb` per origin) — run on redb 5.0.1, a pure-Rust store.
  Each engine migrates the legacy SQLite file once on first open and leaves
  the old file untouched beside it; for the vault, WebStorage, IndexedDB and
  the registry a failed migration returns an error instead of opening an
  empty database (the disk cache, refetchable, logs the failure and starts
  empty). Tests: passwords 11/11, disk_cache 6/6, servo-storage 62/62
  (combined run: 553 passed, 1 skipped). `rusqlite` remains in the build as
  the legacy reader the migration uses, and
  `sea-query`/`vedro-sql`/`vedro-sqlite` remain in the dependency graph
  until the final cutover.
- **Pure-Rust HTTP `zstd` decoding** (`dae750c1abc`, 01/01/2027). HTTP
  response decoding uses `ruzstd` 0.9 instead of `zstd-sys` (C), removing
  `zstd-sys`, `zstd-safe`, and `zstd` from the dependency graph and binary
  (8 new decoder tests; `servo-net` 423 passed).
- **CSS, SVG, scrolling and DOM compatibility.** `-webkit-line-clamp` clamps,
  `text-overflow: ellipsis` shows its ellipsis, `:has()` state changes
  invalidate ancestor anchors (`75b4fa39871`), flex row `nowrap`
  min-content sizing follows Blink, and inline SVGs take the page's live
  `viewBox`, `color`, `visibility`, `opacity`, `fill` and `stroke` on
  clones and restyles (`5dd68b72f76`). Stylo is vendored under
  `third_party/stylo`. Fast wheel/touch/keyboard scrolling clamps the
  rendered offset to the display-port margin and defers excess deltas until
  the next display-list rebuild so rapid scrolling does not flash white
  frames (`5dd68b72f76`). `document.all` exists with `[[IsHTMLDDA]]` and
  legacy callable support (`cadd429a3ca`, `764a310338a`), unblocking
  YouTube search results.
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
- **A Rust video player, behind a preference** (01/01/2027; hardened
  `19badc90aee`, 02/01/2027). Progressive MP4 (H.264 + AAC-LC) can play
  without GStreamer: `servo-media-demux` parses faststart files
  incrementally (the `moov` in the prefix, samples as their bytes arrive,
  with `avcC` and AAC `AudioSpecificConfig` codec configs; `moov`-at-end
  handled on `finish()`, including zero-sized EOF `moov` boxes), a
  VideoToolbox decoder hands back packed BGRA frames (5 tests over 3 real
  H.264 fixtures), and `RustPlayer` runs the demux, Symphonia audio decode,
  cpal output and a Rust A/V clock. On 02/01/2027 (`19badc90aee`), the
  Speex resampler was wrapped as one mono instance per channel — fixing an
  upstream `speexdsp-resampler 0.1.0` stereo channel-corruption bug as well
  as the empty-slice and channel-change panics that had blocked
  `movie_5.mp4` — and `moov`-at-end replay, `Duration::MAX` seek
  saturation, and immediate non-MP4 / fragmented-MP4 / HE-AAC rejection
  were hardened in code. Anything outside that subset — VP9, Opus, WebM,
  fragmented MP4, HEVC, AV1, HE-AAC, DRM, files over 32 MiB, a `moov` past
  the first 4 MiB, no supported video track, or an unsupported audio codec
  — falls back to GStreamer, replaying the bytes already buffered. The pref
  `media_rust_player_enabled` stays **off by default** (exposed as an
  opt-in toggle in `about:settings`) pending post-hardening macOS unit and
  video-suite verification. Earlier baseline probe on `test-1s.mp4`: 1.21 s
  against GStreamer's 1.32 s without seek, and 0.72 s against 0.79 s with
  seek (demux tests 15/15, media-gstreamer 35/35 before the 02/01
  hardening).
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
  failure. On 01–02/01/2027 (`764a310338a`, `488df588b4f`), fixes landed in
  engine code for the C1–C5 timeout/conformance causes: `Client.postMessage`
  routed to the client's pipeline, `{type: "module"}` evaluation without
  deadlocking module script fetches or top-level `await`, skipping
  self-interception on worker `importScripts`/XHR/module fetches,
  lifecycle state updates and a non-blocking `SWThreadReaper` on
  unregister, `WindowClient.focus()`/`navigate()`, `FetchEvent`
  `clientId`/`resultingClientId`/`cancelable`/`handled`/immutable headers
  and metadata, and removal of panics in `components/script/dom/serviceworker/*`.
  Re-running the full `/service-workers/` WPT suite after Wave 2 wiring and
  rebuilding is still pending.
- **Built-in pure-Rust Ad & Tracker Blocker** (`5f48a6ebfa4`, 02/01/2027).
  `components/net/adblock.rs` is wired into `http_fetch` and **on by
  default** (`network_adblock_enabled: true`). It ships 229 curated ad and
  tracker domains, 3 third-party-only Meta tracker domains (exempt on
  Meta's own domains), 31 built-in cosmetic CSS selectors, and an ABP
  (`||domain^`, `@@||domain^`, `##selector`) and hosts-file rule parser
  loading optional user rules from `<config_dir>/adblock-rules.txt`. It
  never blocks top-level document navigations (`Destination::Document`),
  first-party hosts, local/special URLs, or per-site allowlisted hosts.
  Exposing `servo::adblock`, injecting cosmetic CSS through
  `UserContentManager`, and connecting the toolbar shield/settings controls
  are wired in Wave 2 before build verification.
- **Password Manager** (`password_manager_enabled` and
  `dom_credential_management_enabled`, on by default). Credentials are
  stored per origin in `password-vault.redb` (XChaCha20-Poly1305 encrypted;
  macOS login Keychain inside the signed `.app`, owner-only key file for
  loose dev binaries), with login-form capture, autofill,
  `navigator.credentials`, and `about:passwords`. On 02/01/2027
  (`77be855f231`), engine and vault support landed for
  `PasswordCredential(HTMLFormElement)` + `CredentialUserData` (`name`,
  `iconURL`), persistent `preventSilentAccess` in `password-vault.redb`,
  a multi-account chooser vault API (`list_for_origin` without decrypting
  plus `get_password`), and an optional macOS Touch ID
  (`LocalAuthentication`) gate (`components/passwords/biometric.rs`) that
  prompts only inside a real code-signed `.app` bundle (skipped in loose
  binaries, headless runs, and tests). Connecting those additions to
  `servoshell`'s UI and testing Touch ID inside a signed `.app` happen in
  Wave 2 and post-build verification.
- **Private Browsing Mode** (`488df588b4f`, 02/01/2027; Wave 2 wiring in
  progress). Builds on Servo's ephemeral private storage and cookie jar
  (`private_http_state`): engine `is_private` propagation
  (`WebViewBuilder::is_private`, `WebView::is_private()`) and
  Constellation-side `StorageEvent` and Service Worker isolation are in
  code. Wave 2 closes the remaining net-layer Service Worker and
  `BroadcastChannel` isolation paths and wires `Cmd+Shift+N`, a distinct
  private-window toolbar indicator, and exclusion from history, session
  restore, download history, and password saving.
- **Pure-Rust default-browser shell modules & `egui` chrome panels**
  (landed in code 02/01/2027; being wired into `servoshell` in Wave 2
  before central build and verification):
  - **Bookmarks & Browsing History** (`0d279348e38`): `redb 5.0.1` stores
    (`bookmarks.redb` with one-time `favorites.json` migration,
    `history.redb` with frecency Omnibox autocomplete and private-mode
    exclusion).
  - **Session Restore, Settings & Auto-Updater** (`e9ad37c5137`): atomic
    `session.json` (private-window exclusion, 50-entry `Cmd+Shift+T`
    closed-tab stack), `settings.json` backing `about:settings`, and a
    GitHub Releases update checker (strict HTTPS-only including redirects,
    SemVer comparison, and constant-time SHA-256 verification helper; it
    checks and verifies releases rather than performing silent in-place
    replacement).
  - **Streaming Downloads Manager** (`e5d883721fb`): background HTTP/HTTPS
    streaming (`hyper` + `hyper-rustls`), RFC 5987 `Content-Disposition`
    parsing, filename sanitization, `.timpim.part` atomic staging files,
    and `downloads.json` (skipping private downloads); engine download
    interception (`Content-Disposition: attachment`, non-inline binary
    MIME types, `<a download>`) and `about:downloads` wire in Wave 2.
  - **MV3 Extensions & UserScripts Runtime** (`d247fed9510`): loads
    unpacked Manifest V3 content-script extensions and `.user.js` scripts
    from `<config_dir>/extensions/`, with a zero-regex `MatchPattern`
    engine and a `chrome.storage.local`/`chrome.runtime`/`browser`/basic
    `GM_*` shim over Servo's `UserContentManager` (content scripts and CSS
    injection only — see gaps below).
  - **macOS Default Browser Integration & Packaging** (`f8516f9958f`):
    `NSAppleEventManager` `kAEGetURL` (`'GURL'`) incoming URL handler
    (`http`/`https`/`file` only), LaunchServices default-browser
    query/setter, `Info.plist` URL and HTML/PDF/SVG document declarations,
    and inside-out Developer ID signing with `Servo.entitlements` plus
    optional `--notarize` and `--dmg` packaging in
    `support/make-timpim-app.sh`. Event-loop wiring lands in Wave 2.
  - **New `egui` 0.38.1 chrome panels** (`292ba21b2a3`): eight standalone
    panel modules covering the Bookmarks Bar, `about:bookmarks`,
    `about:history`, `about:downloads`, `about:settings`,
    `about:extensions`, Find-in-Page (`Cmd+F`), and Omnibox dropdown,
    wired in Wave 2 alongside keyboard shortcuts, Print/Save PDF
    (`Cmd+P`), and an upgraded right-click context menu.
- **Web Animations (partial)** (`947f8f36155`, `dd76861b376`,
  `764a310338a`). `Element.animate()`, `Document.getAnimations()` /
  `Element.getAnimations()`, `KeyframeEffect` timing/easing/interpolation,
  and `CSSAnimation`/`CSSTransition` interfaces are implemented (341 WPT
  subtests moved FAIL→PASS on 01/01/2027); full Web Animations conformance
  is still incomplete and legacy gated pieces stay behind
  `dom_web_animations_enabled` (off).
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
  (ae42a19ef48); decoding itself is still partial (wide-gamut, CMYK,
  premultiplied alpha, progressive, and animated JXL remain open — see
  `docs/timpim-rust-gpu-roadmap.md`).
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

- the 02/01/2027 default-browser pure-Rust feature wave (adblocker,
  bookmarks/history, session/settings/updater, downloads, MV3
  content-script extensions, macOS default-browser handler, private
  browsing, password-manager upgrades, hardened `RustPlayer`, Service
  Worker C1–C5 fixes, and new `egui` panels) has landed in code with Wave 2
  wiring in progress and has not yet completed a post-wiring release build,
  unit/WPT run, and signed-`.app` verification;
- Service Worker and Cache API are in, but not finished. The last full
  `/service-workers/` measurement on 31/12/2026 recorded 342 tests: 252
  ended as expected, 74 timed out, 12 ended in a cleanup error, and one
  (`activation.https.html`) crashed without a stack (300 of 3239 subtests
  failed, timed out or never ran where success is expected; 393 passed
  where the upstream registry expects failure). The C1–C5 timeout/panic
  fixes landed in code on 01–02/01/2027 and have not been re-measured on
  the full suite yet; request bodies in intercepted fetches, Static Router,
  and stored worker scripts remain unimplemented;
- SpiderMonkey remains C++ (needed for JIT speed — no pure-Rust JS engine
  is browser-ready);
- GStreamer remains the default video player and required fallback for
  VP9, Opus, WebM, HEVC, AV1, fragmented MP4, and MSE; `RustPlayer` covers
  progressive MP4 (H.264 + AAC-LC) only and stays off by default;
- no DRM, EME, or Widevine support (absent in upstream Servo and here);
- incremental layout tracks upstream Servo; layout is still all-or-nothing;
- MV3 extensions support unpacked content scripts, CSS injection, and a
  basic `chrome.storage.local`/`chrome.runtime`/`GM_*` shim only — no
  background extension service workers, `declarativeNetRequest`, popup
  pages, `webRequest`, Chrome Web Store CRX install, or cross-origin
  `GM_xmlhttpRequest`;
- Web Animations are partial (basic `Element.animate()` and interpolation
  work; full spec conformance is incomplete);
- vscode.dev answers "The request is blocked", with or without a
  Service Worker;
- CSS that the layout does not implement yet: counters, multiple columns,
  container queries, `mask-image`;
- one process for every tab by default; Servo's multiprocess mode exists
  behind `-M` but stays off;
- macOS notarization is opt-in (`--notarize`) and requires an Apple
  Developer ID Application certificate and `notarytool` credentials;
- built and tried on macOS on Apple Silicon only.

## Building

The prerequisites are Servo's: see [Getting the Code][getting] and
[Building Servo][building] in the Servo Book. Then:

```sh
./mach build --profile timpim -- -p servoshell   # the engine, speed profile (thin LTO, stripped)
support/make-timpim-app.sh                       # assembles and signs timpim.app under ~/Applications
support/make-timpim-app.sh --dmg                 # also builds timpim-<version>.dmg
support/make-timpim-app.sh --notarize --dmg      # Developer ID + Apple notarization (requires credentials)
```

`support/make-timpim-app.sh` signs the inner binary and bundle inside-out with
`support/macos/Servo.entitlements` (required so Hardened Runtime allows
SpiderMonkey's JIT on Apple Silicon). Passing `--notarize` requires a
Developer ID Application signing identity in the keychain and a configured
`xcrun notarytool` profile (`TIMPIM_NOTARY_PROFILE`, default `timpim-notary`).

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
