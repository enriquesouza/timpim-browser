# timpim: speed, memory, Rust and GPU — verified audit and roadmap

Fork (timpim). This document records an adversarially verified audit of
where this browser is slow, where its memory goes, and which of its parts
are C or C++ — and the plan that follows from it.

Updated 30/12/2026 for timpim 0.2.0: the audit below was taken against the
tree at `c26023d73b8`; measurements marked with that 30/12/2026 date were
taken by the coordinator on release builds of `266d919c127` ("the Rust
paths and the Service Worker are on by default") and `b8fec07a00c` ("the
user agent says 0.2.0 too") on `timpim/rust-gpu-media`. The assembled app
(`~/Applications/timpim.app`, build `b8fec07a00c`) was validated
separately: page load, canvas, and the APIs a page can see. Changes of
01/01/2027 (the redb storage move, `ruzstd`, memory trim, and the first
Rust video slice) and 02/01/2027 (the pure-Rust default-browser feature
wave — separating what exists in code, what is enabled by default, and what
is still being wired/verified) are marked in place with their dates.

## How this was verified

Fifty concrete claims (A1–A18 local audit, B19–B25 JavaScript engines,
C26–C33 media, D34–D41 platform dependencies, E42–E50 build and process
model) were each investigated by one agent and then attacked by an
independent critic agent instructed to refute both the claim and the first
agent's verdict — 100 agents in total, read-only, against this tree at
`c26023d73b8`, the shipped `target/release/servoshell` binary, and primary
upstream sources. A verdict below is the critic's final judgment:
*confirmed*, *partial* (core true, wording overstated), *refuted*, or
*contested* (researcher and critic disagree).

Standing rules for everything that follows, set by the project owner:

1. **No functionality is removed.** Slow or heavy features are made
   faster or lazier, never deleted.
2. **Missing features are added**, starting with a password manager.
3. **GPU first**: painting, compositing, media decode, image handling and
   canvas go to the GPU (Metal / VideoToolbox on macOS) wherever that is
   measured to help. JavaScript, layout, networking and cryptography are
   CPU work in every browser and stay there.

## What the audit settled

### Where the C and C++ actually are (macOS)

- The binary is mostly Rust already. Of 55 unique `-sys` crates in
  `Cargo.lock`, 23 reach the macOS build (A2); the big non-Rust parts are
  SpiderMonkey (C++, ~8.4 MiB of code, ~11% of `__text`; its vendored
  ICU data adds ~13 MiB — A1), GStreamer/glib (C, dynamically linked from
  Homebrew — A3), jemalloc (C — A4), aws-lc (C — A5, and *ring does not
  ship* despite sitting in the lockfile), SQLite (C — A6), zstd/zlib
  (C — A7), and ANGLE's shader translator only (C++; rendering is native
  OpenGL via surfman/CGL — A9). FreeType and HarfBuzz C do not run on
  macOS at all (A8, D40); Stylo, image decoding, text shaping (HarfRust),
  canvas (`vello_cpu`, now `vello_gpu` by default) and the HTTP/TLS
  protocol stack are already Rust (A10, D38, D40, D41, D35).
- **SQLite is leaving the build** (01/01/2027). All five uses — HTTP disk
  cache, password vault, WebStorage, client-storage registry and
  IndexedDB — move from SQLite (C) to redb 5.0.1 (pure Rust):
  `cache.redb`, `password-vault.redb`, `webstorage.redb` per origin,
  `reg.redb` and `indexeddb.redb` per origin. Each engine migrates its
  legacy `*.sqlite`/`*.sqlite3` file once on first open and leaves the
  old file untouched; for the vault, WebStorage, IndexedDB and the
  registry a failed migration returns an error and never publishes an
  empty redb file (the disk cache, refetchable, logs the failure and
  starts empty), and the new redb file is built in a temporary/staging
  file and renamed into place. `rusqlite` stays in the build as the
  legacy reader the migration uses, and `sea-query`/`vedro-sql`/
  `vedro-sqlite` stay in the dependency graph until the final cutover.
  Tests: passwords 11/11, disk_cache 6/6, servo-storage 62/62; the
  combined run 553 passed and 1 skipped. On 02/01/2027 (`0d279348e38`),
  Bookmarks (`bookmarks.redb`) and Browsing History (`history.redb`) were
  also written on `redb 5.0.1` (wiring in Wave 2).
- **C `zstd` and dead GStreamer WebRTC libraries removed** (01/01/2027).
  HTTP response `zstd` decoding moved from `zstd-sys` (C) to pure-Rust
  `ruzstd 0.9` (`dae750c1abc`), removing `zstd-sys`, `zstd-safe`, `zstd`,
  and `_ZSTD_` symbols from the binary (8 new decoder tests; `servo-net`
  423 passed; `zlib` stays). Removing the unused GStreamer WebRTC modules
  (`dbf9b69f497`) dropped `libgstwebrtc` and `libgstsdp` (Homebrew dynamic
  libraries 12 → 10).
- Measured again on the shipped 0.2.0 binary (30/12/2026): Rust 67.6 MiB
  (80.6%), C++ 11.6 MiB (13.9% — SpiderMonkey and ANGLE), C 4.6 MiB
  (5.5% — aws-lc, SQLite, jemalloc). The only dynamic libraries are
  GStreamer/glib (C) and the macOS system ones.
- Replacing a C/C++ part with Rust does not by itself save memory or gain
  speed (E47, confirmed): cache budgets, GC sizing and algorithms
  dominate. Every proposed swap below is judged on measurements, not on
  language.

### JavaScript engine

- Keep SpiderMonkey. Boa passes ~94% of Test262 but has no JIT and runs
  75–175× slower on hot loops (B19, confirmed); Nova is at ~80% with no
  WebAssembly (B20); no Rust engine is browser-ready (B21). One small
  browser (Southstar) does ship Boa (B24, refuting "none exist" — it is
  the exception that shows the cost). A swap would also touch 760 files
  in `script` + `script_bindings` (B22). Running an engine inside Wasm
  trades away the JIT for a sandbox (B25) — wrong direction for speed.

### Media

- Dropping GStreamer today would delete all media playback (C32,
  confirmed): MSE play/seek, macOS audio, H.265 detection and WebAudio
  output are this fork's own work on top of it. It stays.
- The Rust media future is a second backend beside it, not a replacement:
  pure-Rust VP9/H.264 decoders became bit-exact in 2026 (`rusty_vp9`,
  `rusty_h264`, `rav1d` for AV1 — C27/C28/C31), and hardware decode is
  reachable from Rust today via `objc2-video-toolbox` (C29, confirmed;
  Ladybird cut video CPU from 45–90% to ~20% this way). The real gap is
  an MSE-grade Rust demuxer (C31): measured 30/12/2026, the
  `servo-media-demux` crate exists but is not linked into the 0.2.0
  binary — work to do, not work done. DRM/EME does not exist in Servo at
  all, so nothing regresses there; Widevine has no open path anywhere.

### Memory and speed: the measured culprits

- The decoded **image cache had no size limit at all** (A16) — fixed in
  Phase 1 below.
- Each window loaded **~106 MiB of system font collections** just for the
  browser chrome (A18) — shared once per process in Phase 1.
- **Layout is all-or-nothing**: any page change re-lays-out everything
  (E48). That, not language mix, is the largest speed gap vs other
  engines; it is upstream Servo's known work in progress.
- Layout used 3 threads regardless of machine (A15) — now follows
  Stylo's own cores×3/4 heuristic, capped at its hard limit of 6.
- The shipped app was a plain `--release` build: no LTO, 16 codegen
  units, unstripped (A11). `strip` alone removes ~45 MB of symbol data
  from the file (not from RAM — E45); thin LTO + 1 codegen unit keeps
  most of fat LTO's speed (E42/E43).
- jemalloc's arena retention is real for discarded tabs (A4); the fork's
  purge fired once, 3 s after discard, and could miss a slow-closing
  script thread (A14) — it now retries.
- A visited page stayed whole in memory after leaving it (01/01/2027,
  `163583e23b9`): the session history kept up to 20 back/forward entries
  alive and the heap was purged only when a hidden tab was discarded.
  `session_history_max_length` is now 2 (older entries reload when
  navigating back or forward) and a load that reaches Complete or
  Stopped schedules the same `purge_freed_pages()` retries; measured
  headless after five heavy pages and a return to `about:blank`, 821 MB
  instead of 1,876 MB.
- Process-per-site raises total RAM for the same tabs (E50); single
  process + tab discarding remains the memory-minimal design.
  Multiprocess stays available behind `-M`, off by default (A13).
- `panic = "abort"` is not usable here: production code relies on
  `catch_unwind` to contain SVG and DOM-binding panics (E45, confirmed).
- The `timpim.app` binary can only be built on a Mac: Servo's `mach`
  rejects `aarch64-apple-darwin` from a Linux host (E49). Linux machines
  can still run engine tests, never produce the macOS app.

## Status matrix: in code, enabled by default, and in progress (02/01/2027)

To avoid conflating standalone code commits with verified runtime features,
this ledger records the state of the tree on 02/01/2027 across four
categories:

1. **Built and measured (`30/12/2026`–`01/01/2027`, on by default unless
   noted):** Phase 1 memory/thread/font/profile fixes; `session_history_max_length = 2`
   and post-load jemalloc purges; `redb 5.0.1` migration for the five
   engine stores (`network_http_disk_cache_enabled` stays off); pure-Rust
   `ruzstd 0.9` HTTP decoding; `vello_gpu` Canvas 2D; AVIF (`servo-avif` +
   `rav1d`) and partial JPEG XL (`jxl-oxide`); GStreamer `vtdec_hw`
   hardware video decode; Rust Symphonia `decodeAudioData`, cpal WebAudio
   sink (ear test pending), Rust/AVFoundation device monitor, and macOS
   AVFoundation capture (permission run pending); core Password Manager
   (`password-vault.redb` + `about:passwords`); Service Worker + Cache API
   baseline; partial Web Animations (`Element.animate`, `KeyframeEffect`,
   interpolation); `:has()` invalidation, `document.all`, live SVG repaint,
   and fast-scroll display-port clamping.
2. **Wired in engine code (`02/01/2027`, pending Wave 2 build and test
   run):**
   - Built-in pure-Rust Ad & Tracker Blocker (`components/net/adblock.rs`,
     `5f48a6ebfa4`) — **on by default** (`network_adblock_enabled: true`);
     `servo::adblock` re-export, cosmetic CSS injection, and UI controls
     wire in Wave 2.
   - Service Worker C1–C5 fixes and panic removal (`488df588b4f`) — **on by
     default** (`dom_serviceworker_enabled: true`); Wave 2 adds central
     `ServiceWorkersMode::None` in `fetch.rs` and
     `WindowClient.visibilityState`/`focused`; full `/service-workers/`
     WPT re-run pending.
   - Password Manager upgrades (`77be855f231`) — **on by default**
     (`password_manager_enabled: true`, `dom_credential_management_enabled:
     true`); `PasswordCredential(HTMLFormElement)`, persistent
     `preventSilentAccess`, chooser vault API, and signed-`.app` macOS
     Touch ID gate are in code; `servoshell` UI wiring in Wave 2 and
     signed-app verification pending.
   - Hardened `RustPlayer` & `servo-media-demux` (`19badc90aee`) — **off by
     default** (`media_rust_player_enabled: false`, exposed opt-in in
     `about:settings`); post-hardening macOS unit/video-suite verification
     pending; GStreamer stays default and fallback.
   - Private Browsing engine isolation (`488df588b4f`) — **opt-in window**;
     Constellation SW/`StorageEvent` isolation in code, net-layer SW and
     `BroadcastChannel` isolation + `Cmd+Shift+N` chrome wiring in Wave 2.
3. **Standalone pure-Rust shell modules & `egui` panels landed in code
   (`02/01/2027`), wiring into `servoshell` in Wave 2 before build &
   verification:** `redb 5.0.1` Bookmarks (`bookmarks.redb`) & History
   (`history.redb`) (`0d279348e38`); Session Restore (`session.json`,
   `Cmd+Shift+T`), Settings (`about:settings`), and HTTPS/SHA-256 GitHub
   Releases Auto-Updater (`e9ad37c5137`); Streaming Downloads Manager
   (`e5d883721fb`, plus Wave 2 engine download interception); MV3
   Content-Script Extensions & UserScripts runtime (`d247fed9510`); macOS
   Default Browser `kAEGetURL` / LaunchServices handler and inside-out
   `Servo.entitlements` / `--notarize` / `--dmg` packaging (`f8516f9958f`);
   and 8 `egui 0.38.1` chrome panels (`292ba21b2a3`, plus Wave 2 shortcuts,
   Print/Save PDF `Cmd+P`, and upgraded context menu).
4. **Explicitly absent or unchanged by design:** SpiderMonkey stays C++
   (JIT); GStreamer stays default and fallback for VP9, Opus, WebM, HEVC,
   AV1, fragmented MP4, and MSE; DRM/Widevine/EME does not exist;
   incremental layout tracks upstream Servo; single-process remains the
   default (`-M` off); WebRTC (`dom_webrtc_enabled`) stays off; macOS
   notarization requires Apple Developer ID credentials via `--notarize`.

## Phase 1 — applied (this change)

Measured baseline before these edits (`footprint`, headless,
<https://example.com>): 107 MB phys_footprint, 535 MB peak. After:
108 MB on the same trivial page (noise — these changes target heavier
pages), and on a synthetic page of forty 800×600 images, 168 MB with the
default 128 MiB image budget vs 156 MB with a 2 MB budget — the budget
works, but images a page is actively displaying are also held by the
DOM and the painter, so the saving grows on pages where images are
loaded and then scrolled past or discarded. Incremental release build:
1m59s. Tests: `servo-config` 12/12, `servo-fonts` 1/1, net image-cache
18/18 including the new budget test; full net suite 413 passed with
3 failures that reproduce identically on the untouched base commit
(a tokio runtime-handle race under plain `cargo test`).

1. **Image cache budget** (`network_image_cache_max_bytes`, default
   128 MiB per WebView): completed loads charge their decoded bytes;
   oldest images are evicted (and re-fetched if needed again) past the
   budget. 0 disables. Covered by
   `test_image_cache_budget_evicts_oldest`.
2. **Layout threads** follow cores×3/4 clamped to Stylo's 1–6 cap
   instead of a fixed 3.
3. **Chrome fonts loaded once per process** (`OnceLock<FontDefinitions>`)
   instead of ~106 MiB of font bytes per window.
4. **Discard purge retries** three times after a tab is discarded, so a
   slowly-closing script thread's pages are still returned.
5. **Honest `Accept` header**: documents no longer advertise
   `image/avif` while AVIF cannot be decoded (servers answered with
   images the browser could not show).
6. **`profile.timpim`** (thin LTO, 1 codegen unit, stripped, speed
   opt-level) and `support/make-timpim-app.sh` prefers it:
   `./mach build --profile timpim -- -p servoshell`.
7. `ohos-deviceinfo-sys` no longer leaks into non-OHOS dependency graphs.

Nothing was removed; every feature keeps working. Deliberately *not*
done, because the audit refuted or warned against it: disabling the JS
JIT (−9 MiB file, keeps tens of MB of JIT code but is the heavy-site
speed — B23), `panic = "abort"` (E45), pure-Rust TLS crypto
(`rustls-rustcrypto` says "DO NOT USE IN PRODUCTION" and would lose
post-quantum X25519MLKEM768 — D34), Turso/Limbo for storage (async API,
not a drop-in — D36), multiprocess by default (A13/E50), and any
feature trimming (would save ~9 MiB of file and ~0 idle RAM — A12).

## Phase 2 — GPU everywhere it pays (measure each step)

1. **Video decode on the Media Engine**: **hardware decode is on and
   guaranteed in-tree** — GStreamer's own `vtdec_hw`/`vtdec`
   (applemedia) already decodes H.264/HEVC/VP9/AV1 via VideoToolbox on
   this Mac, and `servo-media-gstreamer` now raises their registry
   ranks above the software decoders at backend init on macOS so it no
   longer depends on distribution defaults. The pref
   `media_hardware_video_decoding_enabled` (default on) demotes them
   to `Rank::NONE` for a software-only kill switch; per-stream
   fallback is decodebin3's (VP8 proves it: no VT path → `vp8dec`).
   Verified in-browser per codec (H.264/VP9 → `vtdec_hw` "using
   hardware decoder", pref off → libav/`vp9dec`, VP8 → software),
   with frames read back through canvas; at element level a 1080p30
   H.264 clip costs 0.95 s CPU/116 MB via `vtdec_hw` vs 1.78 s/222 MB
   via `avdec_h264` (both incl. the BGRA conversion Servo's sink
   needs). Still open: zero-copy IOSurface→WebRender presentation
   (frames still land in system memory through `videoconvert`; the
   GL path `media_glvideo_enabled` is off by default), an
   `objc2-video-toolbox` backend independent of GStreamer plugins,
   and bundling the applemedia plugin with the app for distribution
   (today it comes from the host's Homebrew GStreamer). Note: in
   headless runs the player stalls after preroll (timers/timeupdate
   starve) with both hardware and software decoders — pre-existing,
   not investigated here.
2. **Canvas 2D on GPU**: **the default, not done** —
   `VelloGPUDrawTarget` (`components/canvas/vello_gpu_backend.rs`)
   implements `GenericDrawTarget` beside `vello_cpu`, selected by
   `dom_canvas_backend` (default `vello_gpu` since the fork flipped
   it: keeping the CPU free is worth more than the <2 ms light-scene
   delta) with automatic fallback to the CPU backend when no wgpu
   device can be created (and always on Android/OHOS, where it is
   not built). Verified: a no-preferences headless run produced the
   GPU backend's exact pixel fingerprint (distinct from the CPU
   backend's on gradient/multiply/text samples). Scenes render offscreen via
   vello 0.12/wgpu 30 (Metal here) and read back premultiplied pixels
   for `snapshot()`; two unit tests pin CPU/GPU parity (including that
   vello's texture is straight-alpha and must be premultiplied on
   readback, and that clearRect needs DestOut — an empty Clear layer
   erases the whole backdrop on GPU). A/B in-browser (1024×768,
   rasterize + readback): light scene (2.5k circles) CPU 4.7 ms vs GPU
   6.4 ms; heavy scene (15k circles + 1k beziers) CPU 24.0 ms vs GPU
   19.2 ms. A future refinement is an automatic per-scene hybrid
   (CPU for provably light command streams); until then the GPU is
   the default per above. Sampled pixels (overlap, gradient, circle,
   destination-out, multiply, clearRect, text presence) matched the
   CPU backend within ±2. Costs: +6 MB binary (second wgpu stack;
   Servo's WebGPU is on wgpu-core 31, vello 0.12 on wgpu 30), shader
   compilation on the first GPU canvas, and every presented frame
   still copies through system memory (no shared-texture path to
   WebRender). Not done, measured 30/12/2026: across the canvas suite
   5 tests pass only on CPU and 5 pass only on GPU — on GPU a stroke
   wider than its shape leaves holes in the interior of the fill.
   Since `594fa5de09e` (31/12/2026) the GPU backend generates a
   stroke's outline with kurbo, the stroker the CPU backend uses, and
   fills that on the GPU: the five holes are gone, and the miter limit
   is decided in f64 rather than in the f16 the GPU stroke used (the
   cause of `2d.line.miter.acute`). One residue, with its reason in the
   expectation file: `2d.path.stroke.scale2` asks for exactly 0 of the
   background on an edge pixel and comes out with 1/255 under a 90°
   rotation scaled 25×50; the CPU backend passes it. `strokeText`
   still uses the GPU's own stroke, so a very wide stroke around text
   keeps the old defect until glyph outlines are extracted. In the other
   direction, five compositing tests with patterns pass on the GPU and
   fail on the CPU; that difference was not looked at.
3. **WebRender presentation**: it is Rust over OpenGL 4.1 via CGL. A
   Metal path (via wgpu-hal's Metal backend, already used for WebGPU)
   is a research spike first — the one prior WebRender-on-Metal
   experiment was *slower* than GL (D39), so this only lands if it wins
   on this hardware.
4. **AVIF and JPEG XL decoding** (missing features, D38): **JPEG XL is
   partial** — pure-Rust `jxl-oxide` 0.12 behind the `image` feature,
   sniffed by codestream/container signature in `servo-pixels`,
   advertised as `image/jxl` in the image `Accept` header, verified
   pixel-exact against the WPT lossless PNG pair in a unit test and
   in-browser via canvas readback (animated JXL decodes its first
   frame for now). Measured 31/12/2026: of the 65 `jpegxl` tests, 14
   fail (13 fail, 1 times out) — wide-gamut, CMYK, premultiplied alpha,
   progressive and animation — and what each is missing is written in
   its expectation file under `tests/wpt/meta/jpegxl/`. `<picture>`
   with `<source type="image/jxl">` was one of them and is fixed
   (`ae42a19ef48`: the srcset MIME list did not know `image/jxl`). A
   JPEG XL file with premultiplied alpha is multiplied twice (the
   decoder hands it over already multiplied, and the pipeline
   multiplies again), an animated one shows its first frame because
   `is_animated()` answers false for the format, and a wide-gamut one
   comes out in its own color space because nothing asks for sRGB and
   no color management exists in the engine for any format. The real
   fix for the first three is a decoder of our own on jxl-oxide's main
   `JxlImage` API instead of its `image` integration, which exposes
   none of this; enabling the crate's `moxcms` color-management
   feature for CMYK was tried and changed nothing. **AVIF is done** — the `servo-avif` crate
   (ISOBMFF demux for stills incl. grids and alpha auxiliary items,
   AV1 via `rav1d` 1.1 behind a small safe wrapper over its C API,
   H.273 YUV→sRGB conversion with range/matrix/transfer/primaries
   handling and crude PQ/HLG tone mapping) feeds `servo-pixels`'
   `ImageFormat::Avif`, and `image/avif` is advertised again. Eight
   unit tests cover solid/identity/limited-range/HLG-10-bit/alpha/
   grid/animated-primary fixtures against ffmpeg-derived reference
   pixels, plus an in-browser canvas-readback check whose photo
   difference vs the source PNG (max 23 at sampled points) exactly
   matches ffmpeg's own decode difference. Limits: sequences decode
   only their primary still item (no animation), ICC profiles are
   ignored in favor of nclx/sequence color, chroma upsampling is
   bilinear, and rav1d is built without its `asm` paths (its build
   script fails in this environment); a 1024×768 photo still decodes
   in ~21 ms in release.
5. **Rasterized-vector-image cache budget**: the same treatment the
   decoded-image cache got in Phase 1 (it is still uncapped — A16).

## Phase 3 — the missing features

1. **Password manager.** `navigator.credentials` exists in the DOM but
   every operation rejects `NotSupported`
   (`components/script/dom/credentialmanagement/`). Plan, in slices:
   (a) **done** — the `servo-passwords` crate
   (`components/passwords/`): per-origin credentials in a redb 5.0.1
   database (`password-vault.redb`; a legacy `password-vault.sqlite3`
   beside it is migrated once on first open and left untouched),
   XChaCha20-Poly1305-encrypted under a random vault key held
   in the macOS login Keychain (`security-framework`), never plaintext
   on disk, with unit tests (11/11, including a no-plaintext-on-disk
   check, migration, and an ignored-by-default real-Keychain round
   trip); (b) **done** —
   form detection in `HTMLFormElement::submit` notifies the embedder
   (`EmbedderMsg::NotifyLoginFormSubmitted` →
   `WebViewDelegate::notify_login_form_submitted`, gated by the
   `password_manager_enabled` pref); servoshell shows an egui save
   prompt, stores into the vault in the profile config dir (macOS:
   Keychain-held key; headless test hooks `TIMPIM_PASSWORD_*`), and
   autofills the first login form on load-complete — verified
   end-to-end headlessly (submit → encrypted vault → fresh process →
   form refilled); (c) **done** — `navigator.credentials` is exposed
   (`dom_credential_management_enabled` on) with
   `get({password:true})` answered from the vault via
   `EmbedderMsg::RequestPasswordCredential` (silent/optional only;
   `required`/`conditional` return null until a chooser UI exists),
   `store()` routed to the same save prompt (same-origin enforced),
   `create()` for password data, and `preventSilentAccess()` honored
   per origin for the session — verified end-to-end headlessly;
   (d) **done** — typing `about:passwords` in the location bar opens a
   chrome window listing saved `(origin, username)` pairs with
   reveal/hide and delete (`PasswordVault::list_stored` never
   decrypts for the list); (e) **in code (`77be855f231`, 02/01/2027),
   UI wiring in Wave 2** — `PasswordCredential(HTMLFormElement)` and
   `CredentialUserData` (`name`, `iconURL`) in WebIDL + DOM, persistent
   `preventSilentAccess` in a `silent_access_blocked` table in
   `password-vault.redb` (cleared atomically by `PasswordVault::put()`),
   multi-account chooser vault API (`PasswordVault::list_for_origin` reads
   metadata without decrypting + `PasswordVault::get_password` decrypts
   only the selected account), and an optional macOS Touch ID
   (`LocalAuthentication`) helper (`components/passwords/biometric.rs`,
   `authenticate_biometric`) gated strictly to real code-signed `.app`
   bundles (skipped automatically in loose dev binaries, unit tests,
   headless runs, non-macOS, or when `TIMPIM_PASSWORD_VAULT_KEY_FILE` /
   `TIMPIM_DISABLE_BIOMETRIC` is set). Still open: completing Wave 2
   `servoshell` wiring (persistent `preventSilentAccess` hook, multi-account
   `egui` chooser modal, Touch ID gate on `about:passwords` reveal) and
   verifying end-to-end in a built, signed `.app`.
2. **Service Worker + Cache API — on by default, measured on real
   sites** (`dom_serviceworker_enabled`, default on since `266d919c127`,
   30/12/2026; also in `--enable-experimental-web-platform-features`).
   Root cause of the dead lifecycle was the embedder web-resource
   round-trip in `RequestInterceptor`: the worker-script fetch waited
   forever for a delegate answer that headless/idle embedders never
   send; service-worker-destination and worker-initiated fetches now
   skip that round-trip, and the script fetch carries its webview id.
   On top of the upstream skeleton this adds `Cache.add`/`addAll`
   (sequential fetch-then-put, atomic on failure), `skipWaiting()`,
   the full fetch-interception path (net consults the per-origin
   `CustomResponseMediator` in `main_fetch`, manager forwards to the
   active worker, new `FetchEvent`/`respondWith` with buffered
   response bodies), and `Clients.claim()` driving
   `navigator.serviceWorker.controller` + `controllerchange` through
   a new constellation→script-thread message. Registration
   installing/waiting/active slots now update in the page, and a
   headless end-to-end probe verifies register → install
   (`caches.open`/`cache.add`) → activate (`skipWaiting` +
   `clients.claim`) → controlled fetch of a synthetic and a cached
   response. **Cache API persistence is done**: each cache's entries
   are snapshotted (postcard, atomic rename) into the per-database
   directory the client-storage registry already allocates on
   `caches.open`, restored on the next open, and removed by
   `caches.delete`; public storage survives restarts, private storage
   inherits its temporary directory. Verified by storage unit tests
   (round-trip incl. corrupt-snapshot tolerance) and a two-process
   browser probe (write → restart → worker reads the asset back with
   zero network fetches; 693-byte snapshot for one small entry).
   After a restart, `caches.has`/`keys`/`delete` see a persisted cache
   without an `open` first: the registry lists its databases, the
   names are registered, and each cache's entries are read on its
   first use (storage test
   `test_persisted_caches_visible_after_restart_without_open`).
   **Registration persistence is done**: the
   manager snapshots `(scope, script)` pairs (postcard) in the
   client-storage registry (`StorageIdentifier::ServiceWorkerRegistrations`)
   and restores them at startup; a restored registration has no
   worker until the next update/register job spawns one. Verified by
   a two-process browser probe (53-byte snapshot; after restart
   `getRegistration` finds the scope inactive, then reactivation
   serves the synthetic response again).
   Measured on real sites, worker on versus off (30/12/2026): YouTube,
   Facebook, Instagram and x.com load the same — none of them registers
   a worker on the public page; Excalidraw's worker (built on Workbox)
   registers, activates and controls the second visit with the page
   intact; the 506 video and Media Source tests are unchanged (463
   pass, the same 43 failures, nothing worse). Two crashes in the
   worker's fetch path were fixed on the way (a run went from 35
   crashes to 1). Cache API: 92 subtests pass where the upstream
   registry expects failure (cache-add, cache-abort, cache-match,
   cache-storage). `caches.match` landed in `913f44f7979` (30/12/2026)
   as a walk through `keys()` and `open()`, which created any cache it
   looked for and blocked the storage thread once per cache; it is now
   one operation on the storage thread, which opens nothing (31/12/2026):
   the 11 `cache-storage-match` subtests pass in all 4 contexts (window,
   worker, shared worker, service worker), and a storage test pins the
   first-created cache answering, the `cacheName` filter, and no cache
   left behind. A `caches.matchAll` that `913f44f7979` had exposed is
   gone with it: the specification gives `CacheStorage` only `match`.
   `getRegistrations()` exists since `003987d0160` and passes 5 of its
   6 subtests (the one that fails unregisters a registration whose
   frame is controlled — the state below that never reaches the page).
   The conformance suite, the whole of `/service-workers/` measured on
   31/12/2026: 342 tests, 252 end as expected, 74 time out, 12 end in
   a cleanup error, 1 crashes (`activation.https.html`, now and then,
   no stack in the log); of 3239 subtests, 300 fail, time out or never
   run where success is expected, and 393 pass where the upstream
   registry expects failure. Against 30/12: 70 subtests pass that did
   not, and 2 do not — `referrer-policy-header.https.html`, where a
   redirected navigation leaves an empty referrer on the document; it
   fails the same way with the 0.2.0 binary of that night and with the
   media preferences off, so the cause is not isolated. The timeouts
   were read in the code and group into five causes: (C1) a worker's
   `postMessage` to a client is delivered to the container that
   registered, looked up by the client's URL instead of its scope or
   pipeline, so the client never hears it (about 13 tests); (C2) a
   `{type: "module"}` worker is evaluated as a classic script and
   there is no Static Router (about 19 tests); (C3) a worker's own
   requests (`importScripts`, `fetch`, `cache.add`) are intercepted
   again, and the synchronous `importScripts` deadlocks for the 30 s
   of the network timeout; (C4) `installing`/`waiting`/`active` changes
   are never queued to the documents, `unregister` reports no
   `redundant`, and a script that fails to load leaves `register()`
   pending forever; (C5) the request a `fetch` event sees carries only
   URL, method, headers and body (no referrer, client id, cache mode,
   integrity), and `WindowClient.focus()`/`navigate()` never settle.
   **01/01–02/01/2027 C1–C5 and panic-removal update (`764a310338a`,
   `488df588b4f`, pending post-build WPT re-run):** C1 (`Client.postMessage`
   routed to the client's own pipeline), C2 (`{type: "module"}` evaluation
   without deadlocking module script fetches or top-level `await`, deferring
   only SW lifecycle/fetch/message events while keeping worker control
   messages flowing; `ServiceWorkersMode::None` on module script fetches),
   C3 (skipping self-interception on worker `importScripts` and XHR),
   C4 (registration lifecycle state updates, async module install gating,
   and non-blocking worker thread joins on a dedicated `SWThreadReaper`
   thread during `unregister`/drop), and C5 (`WindowClient.focus()` and
   `WindowClient.navigate(url)` routed through Constellation; `FetchEvent`
   `clientId`, `resultingClientId`, `cancelable`, real `handled` promise,
   immutable `request.headers`, and full request metadata) landed in engine
   code alongside removal of `.unwrap()`/`.expect()` panics across
   `components/script/dom/serviceworker/*`. Wave 2 adds central
   `ServiceWorkersMode::None` in `RequestBuilder::with_global_scope` and
   `WindowClient.visibilityState`/`focused`. Re-measuring the full
   `/service-workers/` WPT suite after the Wave 2 build is still pending.
   Still open: request bodies
   in intercepted fetches (GET/HEAD/OPTIONS only), Static Router,
   control at navigation time without `clients.claim()`,
   `Clients.openWindow` / `ServiceWorkerContainer.ready` edge cases,
   `registration.update()` / `onupdatefound` tasks, and stored worker
   scripts (update re-fetches).
2b. **Keychain prompt loop fixed** (macOS). Every loose dev/test binary
   launch read the password-vault key from the login Keychain, and
   each rebuild's fresh ad-hoc code hash voided the stored "Always
   Allow" ACL, so macOS prompted on every run. Now only the shipped
   `.app` uses the Keychain (loose binaries use the owner-only key
   file next to the vault), the Keychain provider caches the key in
   RAM (one read per process), and `support/make-timpim-app.sh` signs
   the app with the stable Developer ID identity when present so the
   ACL survives rebuilds. Verified: a headless loose-binary login
   save created only the file key, with zero `securityd` activity.
3. **Web Animations, CSS counters, multi-column, container queries
   (style), `mask-image`** — the remaining gaps listed in the README,
   in the order real sites need them. Progress through `01/01/2027`
   (`947f8f36155`, `dd76861b376`, `764a310338a`, `75b4fa39871`,
   `5dd68b72f76`, `cadd429a3ca`): `Element.animate()`, `Document`/`Element`
   `getAnimations()`, `KeyframeEffect` timing/easing/interpolation, and
   `CSSAnimation`/`CSSTransition` interfaces landed (341 WPT subtests
   FAIL→PASS before final rounds; `dom_web_animations_enabled` remains off
   for legacy gated pieces and full spec conformance is still incomplete).
   In parallel, `:has()` state invalidation, Blink-matching flex row
   min-content sizing, `document.all` (`[[IsHTMLDDA]]` + callable
   legacycaller), live SVG `viewBox`/style-key repaints, and fast-scroll
   display-port clamping landed. CSS counters, multi-column, container
   queries, and `mask-image` remain unimplemented.
4. **Incremental layout adoption**: track upstream Servo's incremental
   layout work and take each piece as it lands; it is the single
   biggest speed item (E48).
5. **Built-in pure-Rust Ad & Tracker Blocker (`components/net/adblock.rs`,
   `5f48a6ebfa4`, 02/01/2027)** — **wired in `http_fetch` and on by
   default** (`network_adblock_enabled: true`). Includes 229 curated
   ad/tracker domains, 3 third-party-only Meta tracker domains (exempt on
   Meta's own domains), 31 built-in cosmetic CSS selectors, O(label-count)
   suffix matching (zero regex), live global/per-host counters, and an
   ABP/hosts rule parser loading `<config_dir>/adblock-rules.txt`. Never
   blocks top-level document navigations (`Destination::Document`),
   first-party hosts, local/special URLs, or per-site allowlisted hosts.
   Wave 2 re-exports `servo::adblock`, injects cosmetic CSS via
   `UserContentManager`, and connects the toolbar shield and settings
   toggle; post-build testing is pending.
6. **Private Browsing Mode (`488df588b4f`, 02/01/2027 + Wave 2)** —
   builds on Servo's separate ephemeral storage and in-memory cookie jar
   (`private_http_state`); engine `is_private` propagation
   (`NewWebViewDetails`, `WebViewBuilder::is_private`,
   `WebView::is_private()`) and Constellation-side `StorageEvent` and
   Service Worker isolation are in code. Wave 2 closes the remaining
   net-layer Service Worker (`private_http_state` bypassing
   `CoreResourceManager::sw_managers`) and `BroadcastChannel`
   (`(ImmutableOrigin, bool)` key) isolation paths, and wires
   `Cmd+Shift+N`, a private-window toolbar badge, and exclusion from
   history, session restore, download history, and password storage.
   Build and isolation verification are pending.
7. **Pure-Rust `redb 5.0.1` Bookmarks & Browsing History
   (`ports/servoshell/browser/{bookmarks,history}.rs`, `0d279348e38`,
   02/01/2027)** — standalone stores in code: `bookmarks.redb` (folders,
   search, Netscape HTML export, one-time atomic migration from legacy
   `favorites.json` leaving the old file untouched) and `history.redb`
   (visit/title tracking with private-mode and non-web-scheme exclusion,
   plus frecency-ranked Omnibox autocomplete combining history and
   bookmarks). Wired into `servoshell` in Wave 2; build and runtime
   verification pending.
8. **Pure-Rust Session Restore, Settings & GitHub Releases Auto-Updater
   (`ports/servoshell/browser/{session,settings,updater}.rs`,
   `e9ad37c5137`, 02/01/2027)** — standalone modules in code:
   `session.json` (atomic `0o600` writes, private-window and internal-URL
   exclusion, 50-entry `Cmd+Shift+T` closed-tab stack), `settings.json`
   (`about:settings`, search engine presets + custom URL, startup behavior,
   zoom, downloads dir, adblock/accessibility/VideoToolbox/Rust-player
   toggles), and `updater.rs` (GitHub Releases check over strict HTTPS
   including redirects via `hyper-rustls` + `aws-lc-rs`, SemVer compare,
   and constant-time SHA-256 verification helper; check/link/verify only,
   not an in-place silent self-installer). Wired in Wave 2; build and
   runtime verification pending.
9. **Pure-Rust Streaming Downloads Manager
   (`ports/servoshell/browser/downloads.rs`, `e5d883721fb`, 02/01/2027)**
   — standalone manager in code: background HTTP/HTTPS streaming (`hyper` +
   `hyper-rustls`, up to 10 redirects, `http`/`https` checked per hop),
   RFC 5987 / RFC 6266 `Content-Disposition` filename parsing, hostile
   filename sanitization (traversal, NULs, controls, BiDi RTLO, reserved
   names, 200-byte UTF-8-safe cap), atomic `.timpim.part` staging files
   cleaned up on cancel/error, collision numbering via `create_new`, and
   `downloads.json` (skipping private downloads). Engine download
   interception (`Content-Disposition: attachment`, non-inline binary MIME
   types, `<a download>`) and `about:downloads` wire in Wave 2; build and
   runtime verification pending.
10. **Pure-Rust MV3 Extensions & UserScripts Runtime
    (`ports/servoshell/browser/extensions.rs`, `d247fed9510`, 02/01/2027)**
    — standalone runtime in code: loads unpacked Manifest V3
    content-script extensions and `.user.js` scripts from
    `<config_dir>/extensions/` (`extensions-state.json`), zero-regex MDN
    `MatchPattern` matcher, path-traversal-guarded installer, and injected
    JS/CSS via `UserContentManager` with a `chrome.storage.local`
    (+ `onChanged`), `chrome.runtime`, `browser`, and basic `GM_*` shim.
    Wired into `servoshell` and `about:extensions` in Wave 2; build and
    runtime verification pending. Honest scope boundary: content scripts
    and stylesheets only — no background extension service workers,
    `declarativeNetRequest`, popup/action pages, `webRequest`, Chrome Web
    Store CRX install, or cross-origin `GM_xmlhttpRequest`.
11. **macOS Default Browser Integration & Packaging (`f8516f9958f`) and
    Pure-Rust `egui` Chrome Panels (`292ba21b2a3`, 02/01/2027)** —
    `ports/servoshell/platform/macos/url_handler.rs` implements
    `NSAppleEventManager` `kAEGetURL` (`'GURL'`) URL handling
    (`http`/`https`/`file` only, rejecting `javascript:`/`data:`),
    cold-start queueing + warm dispatch, and LaunchServices default-browser
    query/setter, matched by `http`/`https` and HTML/PDF/SVG declarations
    in `Info.plist`. `support/make-timpim-app.sh` signs inside-out with
    `support/macos/Servo.entitlements` (required for SpiderMonkey JIT under
    Hardened Runtime on Apple Silicon; no deprecated `--deep`) and adds
    optional `--notarize` (requires Apple Developer ID signing identity and
    `xcrun notarytool` keychain profile) and `--dmg` (UDZO installer).
    Eight self-contained `egui 0.38.1` panel modules under
    `ports/servoshell/desktop/panels/` cover the Bookmarks Bar,
    `about:bookmarks`, `about:history`, `about:downloads`,
    `about:settings`, `about:extensions`, Find-in-Page (`Cmd+F`), and
    Omnibox dropdown. Wave 2 wires the macOS URL handler into the event
    loop, mounts the panels in `gui.rs`, adds keyboard shortcuts and
    Print/Save PDF (`Cmd+P`, screenshot-to-PDF-1.4 via `flate2`), and
    upgrades the right-click context menu (`dialog.rs`); build, test, and
    signed-`.app` verification are pending.

## Phase 4 — retire GStreamer piece by piece (no big-bang swap)

The media backend boundary already decomposes the problem: one
`Backend` trait (`components/media/servo-media/lib.rs`) creates the
player, MSE streams, capture streams, the WebAudio context and
WebRTC; `Player` already exposes the MSE push model
(`push_data`/`add_stream`/`push_stream_data`/`buffered`), and
`AudioBackend` (`make_decoder`/`make_sink`/`make_streamreader`) is a
separate trait. Plan: a new `backends/rust` backend that delegates
everything to the GStreamer backend and replaces one piece at a
time, each flip gated by an A/B probe against the GStreamer path
(nothing is removed until the Rust piece measures equal or better):

1. **`decodeAudioData`** — **done**. Behind
   `media_rust_audio_decoder_enabled` (default on),
   `AudioBackend::make_decoder` returns the pure-Rust Symphonia
   decoder (`audio_decoder_symphonia.rs`); anything Symphonia
   cannot decode (e.g. Opus) hands the original bytes/callbacks to
   the GStreamer decoder, so no format is lost. Resampling to the
   context rate reuses the graph's Speex resampler. Verified A/B
   headlessly (0.5 s 44.1 kHz stereo tone → 48 kHz context):
   WAV/FLAC/MP3/Vorbis are sample-exact in length (24000 frames;
   GStreamer keeps MP3/Vorbis encoder padding), peaks/energies
   match to resampler phase, Opus output is bit-identical via the
   fallback, and decode wall time drops from GStreamer's
   pipeline-bound 4–56 ms to ~4 ms per clip. The AAC priming gap is
   closed on HEAD (`audio_decoder_symphonia.rs`): the decoder cuts encoder
   priming/padding from `iTunSMPB` (incl. Binary-typed tags), `Track`
   delay/padding, or the MP4 edit list (rate-1 entries only), scoped to
   the decoded track, distrusting stale tags whose declared total
   disagrees with the decoded length, and never trimming a decode that
   dropped packets — 13 unit tests green (Colab). Runtime check against a
   real M4A is still pending a Mac app build. Unmerged experimental slices
   remain on `timpim/agents/*` branches awaiting serial integration and
   verification.
2. **Audio output** (`audio_sink.rs`) → cpal over CoreAudio/ALSA/
   WASAPI — **on by default since `266d919c127`** (30/12/2026):
   measured against the GStreamer sink (the context runs the same time
   and nothing reaches the GStreamer sink); nobody has heard the result
   yet, so the proof by ear is pending. The device monitor
   (`device_monitor.rs`) rode along and is **the default** since
   `a03eccfa500`: measured equal to the GStreamer monitor — 5 devices,
   the same names. On 01/01/2027 Rust camera enumeration on macOS was
   added in `device_monitor_rust.rs`: AVFoundation's
   `devicesWithMediaType:` lists built-in, USB and Continuity cameras
   without creating a capture session or triggering a permission prompt;
   other platforms still take video devices from GStreamer, which also
   fills any kind the Rust path cannot enumerate.
3. **Progressive playback** (`player.rs`/`source.rs`) → demux with
   mp4parse (ISOBMFF) / a Matroska demuxer (WebM), decode with
   rav1d (AV1, already in-tree), VideoToolbox via objc2
   (H.264/HEVC), Symphonia (audio), and a Rust A/V clock; split by
   container×codec so each combination flips independently. Measured
   30/12/2026: the `servo-media-demux` crate exists but is not linked
   into the 0.2.0 binary — the demux piece is still work to do. **First
   slice, in the working tree on 01/01/2027, behind
   `media_rust_player_enabled` (default off, so `GStreamerPlayer` is
   built exactly as before):** `servo-media-demux` parses faststart MP4
   incrementally (the `moov` in the prefix, samples as their bytes
   arrive via `NextSample`, and the codec configurations exposed as
   `TrackCodecConfig::Avc(avcc)` from `avcC` and
   `TrackCodecConfig::Aac(decoder_specific_config)` from `esds`; a
   `moov` at the end still goes through `finish()`), `video_toolbox.rs`
   decodes H.264 to packed BGRA through VideoToolbox (5 tests with 3
   real H.264 fixtures), and `RustPlayer` (`rust_player.rs`) plays
   progressive MP4 H.264 + AAC-LC: demux, VideoToolbox video, Symphonia
   audio and cpal output, one worker thread paced by the audio device
   clock. Anything outside that subset — a non-MP4, a `moov` not in the
   first 4 MiB, HEVC/VP9/AV1, Opus/HE-AAC, fragmented MP4 (`moof`),
   encrypted files, over 32 MiB, no supported video track, an unsupported
   audio codec, or a second video/audio track — replays the bytes already
   buffered into `GStreamerPlayer` and proxies to it. Measured on the
   video probe with `test-1s.mp4` (clip-h264): 1.21 s against GStreamer's
   1.32 s without seek, and 0.72 s against 0.79 s with seek (demux tests
   15/15, media-gstreamer 35/35 before the 02/01 hardening). **Hardened in
   code on 02/01/2027 (`19badc90aee`), kept OFF by default
   (`media_rust_player_enabled`, exposed opt-in in `about:settings`):**
   multi-channel `speexdsp_resampler::State` was replaced with
   `AudioResampler` holding one mono resampler per channel — fixing both an
   upstream `speexdsp-resampler 0.1.0` stereo channel-corruption bug and
   the empty-slice / channel-change panics that had blocked `movie_5.mp4`
   — with sample-rate/ratio/playbackRate bounds checks and non-empty EOS
   drain. `moov`-at-end (`finish()`, including ISO 14496-12 §4.2
   zero-sized trailing `moov` boxes), `sample_index_at_time` saturation on
   `Duration::MAX`, immediate non-MP4 / fragmented-MP4 (`moof`/`mvex`) /
   HE-AAC rejection, and single-call buffered byte replay into
   `GStreamerPlayer` without tail loss were also hardened, with 12 new unit
   tests across `rust_player.rs` and `servo-media-demux`. Post-hardening
   macOS build, unit tests, and WPT video smoke runs (`movie_5.mp4`,
   `test-1s.mp4`, `white.mp4`, WebM/MSE fallback) are pending before
   considering flipping the default. The remaining container×codec
   combinations (AV1, HEVC, VP9, Opus, WebM, fragmented MP4, MSE) stay on
   GStreamer as default/fallback.
4. **MSE** (`mse.rs`) → incremental fragmented-MP4/WebM segment
   parsing on top of the same decode path (the YouTube piece).
5. **Camera/microphone capture** (`media_capture.rs`) →
   AVFoundation via objc2 on macOS — **on by default since
   `266d919c127`**; it compiles, and the capture itself has not been
   exercised (it waits on the macOS permission prompt).
6. **WebRTC** → a pure-Rust stack (str0m or webrtc-rs): the old
   GStreamer `webrtc.rs`/`datachannel.rs` were removed on 01/01/2027
   (nothing called them). str0m is compiled in and the backend is on by
   default since `266d919c127`, but pages do not see WebRTC —
   `dom_webrtc_enabled` is still off, because the sketch loads data
   channels only, no audio or video, and its one local candidate is a
   loopback address written by hand (no STUN). `9c55c6c7b7b` connected
   what was written but never reached the engine: the SDP is parsed
   before it is applied, a data channel's ordered, reliability,
   negotiated and protocol settings are handed to str0m, and a channel
   the peer closes is torn down. Nothing of this has been exercised
   against another endpoint. Isolated, so it can go last.

Only the genuinely-impossible pieces stay C until the ecosystem
closes them: production-grade H.264 *software* decode in pure Rust
(irrelevant on macOS behind VideoToolbox; GStreamer remains the
software fallback meanwhile), and Opus decode (Symphonia demuxes
but does not decode Opus; options are libopus bindings or a
transliteration). Servo has no EME/Widevine, so DRM costs nothing.
glib/GStreamer links out of the binary only when the last
delegated piece flips.

## The four portals, measured (31/12/2026)

Headless 1280×800, 1.0 device pixel ratio, a throwaway profile, CPU
sampled over 10 s after the page settled (one reading each, so the
numbers move by a few points from load to load):

| page | loaded | CSS animations in loop | CPU before | CPU after |
|---|---|---|---|---|
| alugue.io | 0.35 s | 104 (`media-shimmer`, `media-spin`, in `.media-loader::after/::before`) | 48–53% of a core | 39% |
| UOL | 2.6 s; crashed 1 load in 3 | ~19 | 50–60% | 34% |
| Terra | 2.0 s | 4 spinners stuck (`.loading-app::after`) | 57–100% | 26% |
| CNN Brasil | never fires `load` (readyState interactive at 34 s) | 10 (`ping`, `rfm-marquee`) | 50–61% | 43% |

What was fixed that evening, all committed and each with a test:

1. **Animations out of sight are not painted** (`ecd571ca215`): the tick
   marks dirty only the animated nodes within one viewport of the
   screen; the rest get one frame every 12 ticks (≈200 ms) so a node
   that an animation brings into view is noticed; scrolling and
   resizing look again at once; `getComputedStyle()` marks the node
   dirty before reading it, so a style query is current. A 300-card
   shimmer page measures 49% → 1% with the cards below the fold and
   51% → 15% with six spinners in sight.
2. **The UOL crash** (`3b2ff53b368`): a parser aborted in the middle of
   a `document.write()` (a custom element reaction calling
   `document.open()`) kept receiving the rest of the text; it ended in
   a panic inside html5ever or on the `input.is_empty()` assertion.
   `abort()` now empties the buffers of the writes in progress too.
   6 loads of UOL afterwards, no crash.
3. **HTTP/2 GOAWAY** (`8a446aa15a3`): a body-less request the server
   refused with a remote GOAWAY (nothing of it read, RFC 9113 §5.4.1)
   is sent once more. Six such errors per load of terra.com.br before;
   none in the following loads.
4. Checked and left alone: mixed content — `http://` images, audio and
   video inside `https://` pages are already upgraded to `https://` as
   the standard asks; the two "Blocked as mixed content" messages on
   Terra are content Chrome blocks as well.

Known and not done: `document.getAnimations()` still answers an empty
list (the UOL player calls `t.animate is not a function`); CNN's load
event never fires; two SVG/XHTML documents with scripts never finish
loading (both also fail on the previous binary); `periodic-background-sync`
and two other `PermissionName` values are not in the enum (Terra logs a
TypeError, nothing breaks); the 29 px overflow of UOL's `flashFeedCard`
carousel; `Registration has no active worker` on Terra.

## Verdict ledger (critic-final)

Confirmed: A6, A7, A10, B19, C27\*, C29, C32, C33, D36, D38, E45, E47.
Partial (core true, wording overstated): A1, A2, A3\*, A4, A5, A8, A9,
A11, A12, A13, A14, A15, A16, A17, A18, B20, B21, B22\*, B23, B25, C26,
C28, C30, C31, D34, D35, D37, D39, D40, D41, E42, E43, E44, E46, E48,
E49, E50. Refuted: B24 (\* = contested between researcher and critic).
