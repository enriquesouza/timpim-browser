# timpim: final post-integration benchmark protocol

Fork (timpim), branch `timpim/rust-gpu-media`. This is the one protocol
for the final measurement after integration: **timpim vs Chrome vs Brave
vs Ladybird, on this machine, one heavy job at a time**. It reuses the
existing Speedometer harness instead of inventing a second one. Nothing
here removes a feature or a fallback; every A/B below flips an existing
pref and flips it back.

Companion runner: `support/bench/run_bench.py` (serial, lock-guarded,
`--dry-run` prints the plan without launching anything). Probes:
`support/bench/probes/canvas.html`, `support/bench/probes/video.html`.

## 0. Verified facts this protocol is built on

Measured/inspected on 2026-12-30 against this tree and this Mac:

- Machine: Apple M3 Max, 16 cores, 64 GiB RAM, macOS 27.3 (26C62).
  Idle load at inspection time was **not** idle (`vm.loadavg` 6.0–7.2),
  which is exactly why §2 gates every run on load.
- Browsers installed in `/Applications`: Google Chrome 159.0.8154.113,
  Brave Browser 158.1.100.62, Ladybird 2026.52.1, Servo.app. Record
  these versions in every result set; a Brave/Chrome major-version skew
  (158 vs 159 today) is reported, never silently normalised away.
- timpim binary: `target/release/servoshell` exists (182 MB, identifies
  as `timpim` in `--help`); `target/timpim/` is **empty**, so the
  `profile.timpim` build (thin LTO, 1 codegen unit, stripped —
  `Cargo.toml:503-509`) has not been produced yet. The final run must
  build it first (§1) and benchmark that binary, with the plain
  `release` binary kept as the regression baseline.
- Existing Speedometer harness (the `speedometer-harness` item):
  `./mach test-speedometer` in `python/servo/testing_commands.py:612`,
  implemented by `speedometer_runner` (`:791`): runs the binary
  headless at `--window-size=1100x900` against
  `https://servospeedometer.netlify.app?headless=1` with
  `--pref dom_allow_scripts_to_close_windows`, 120 s timeout, parses
  the JSON the page prints to stdout, reports `Score mean ± delta`,
  and converts to Bencher BMF via `speedometer_to_bmf` (`:759`, ms→ns
  latency / score, profile-prefixed keys). CI drives the same path
  (`.github/workflows/bencher.yml:114-118`, merged by
  `etc/ci/bencher.py merge`). A WebDriver variant exists at
  `etc/ci/scenario/servo_speedometer.py` (Selenium, reads
  `benchmarkClient._formattedJSONResult({modern: true})`).
- Existing page-load harness: `./mach test-perf`
  (`testing_commands.py:152`) → `etc/ci/performance/test_perf.sh`
  (tp5n pageset + servo-warc-tests replay via pywb). It is Servo-only
  and stale (virtualenv/pip bootstrap), so §4 uses it only as the
  Servo-continuity check, not as the cross-browser vehicle.
- servoshell flags used below all exist in `--help`: `-z/--headless`,
  `-x/--exit`, `--window-size`, `--pref`, `--config-dir`,
  `--device-pixel-ratio`, `-M/--multiprocess` (off by default; keep
  off — single-process is the memory-minimal design, roadmap A13/E50).
- Ladybird automation: `/Applications/Ladybird.app/Contents/MacOS/`
  ships `ladybird-driver`, a WebDriver server (`--listen-address`,
  `--port`, `--headless`, `--profile-path`, `--stats-log-dir` JSONL
  process stats, and `--force-cpu-painting` which must stay **off**).
  So Ladybird is driven the same WebDriver way as
  `etc/ci/scenario/servo_speedometer.py`, not by DOM dumping.
- Roadmap numbers that become regression anchors (§7):
  `footprint` headless example.com = 107 MB phys / 535 MB peak before
  Phase 1, 108 MB after (`docs/timpim-rust-gpu-roadmap.md:101-104`);
  canvas A/B 1024×768 rasterize+readback: light 2.5k circles CPU
  4.7 ms vs GPU 6.4 ms, heavy 15k circles + 1k beziers CPU 24.0 ms vs
  GPU 19.2 ms (`:181-184`); 1080p30 H.264 element-level decode
  `vtdec_hw` 0.95 s CPU/116 MB vs `avdec_h264` 1.78 s/222 MB
  (`:155-158`). Known caveat carried into §5: in headless Servo the
  media player stalls after preroll (timers starve) on both hardware
  and software decoders (`:163-166`) — video timing in timpim is
  therefore measured headed or by element-level decode, never by
  headless playback wall-clock alone.
- House rules binding here: at most **one heavy job at a time** on this
  Mac; **never `taskpolicy -b`** (it pins work to the 4 E-cores; use
  normal priority or `nice -n 10`); Chromium-family runs use the Metal
  GPU (`--use-angle=metal --enable-gpu --ignore-gpu-blocklist`),
  never SwiftShader/`--disable-gpu`; check
  `~/.local/bin/colab-dev check` before heavy work. Benchmarking is
  the documented exception to "build/test on Colab": the timpim.app
  binary can only be built on a Mac (roadmap E49) and the comparison
  is meaningless unless all four browsers run on the same Apple
  Silicon GPU/Media Engine. Colab may still hold unrelated work, but
  no local heavy job may overlap a measurement window.

## 1. Build under test (serial, once)

```sh
~/.local/bin/colab-dev check          # record verdict in env.json; see §0 exception
sysctl -n vm.loadavg                  # must be < 4.0 (1-min) before building
./mach build --profile timpim -- -p servoshell   # THE one heavy job; nothing else runs
support/make-timpim-app.sh            # prefers profile.timpim (roadmap Phase 1.6)
```

Record: `git rev-parse HEAD`, `git status --porcelain` (must be clean
or the dirt is listed verbatim), `shasum -a 256` of
`target/timpim/servoshell` and of the baseline
`target/release/servoshell`, and `./etc/ci/bencher.py filesize` BMF
for both (same key shape CI uses). Do not rebuild between browser
blocks; one build serves the whole matrix.

## 2. Pre-flight gate (before every block, enforced by the runner)

1. Acquire the bench lock (`$TMPDIR/timpim-bench.lock`, `flock`
   non-blocking). If held, stop — another heavy job owns the machine.
2. `os.getloadavg()[0] < 4.0` on this 16-core Mac, and no `rustc`,
   `cargo`, `colab` sync, or other browser process alive (`pgrep`).
   Close Chrome/Brave/Ladybird/Servo.app GUI instances first.
3. On AC power (`pmset -g batt` shows `AC Power`); note thermal state
   (`pmset -g therm` / `macmon` snapshot) in `env.json`. If the
   machine is already heat-soaked from the §1 build, wait for the
   load gate plus a 5-minute cooldown before the first block.
4. Fresh, empty profile per browser per run (temp dirs, deleted after):
   Chromium `--user-data-dir`, Ladybird `--profile-path`, timpim
   `--config-dir`. No extensions, no sync, no restore-session.
5. Fixed geometry everywhere: window 1100×900, device pixel ratio 1
   (`--device-pixel-ratio=1.0` on timpim; `--force-device-scale-factor=1`
   on Chromium), same display, no other window occluding in headed runs.

## 3. Speedometer 3 (primary score)

Two numbers per browser, never conflated:

- **S-continuity (timpim only):** the harness exactly as CI runs it —
  `./mach test-speedometer --bin target/timpim/servoshell --profile timpim --bmf-output <out>/speedometer-timpim.json`,
  and once with `--bin target/release/servoshell --profile release`
  as the baseline. This keeps comparability with Bencher history.
- **S-cross (all four):** one **pinned local** Speedometer 3 copy for
  everyone, because the netlify URL can drift and adds network
  variance. Clone once, outside the measurement window:
  `git clone --depth 1 --branch 3.0 https://github.com/WebKit/Speedometer support/bench/Speedometer`
  (record the exact tag/commit; if the clone is missing the runner
  skips S-cross and says so — it never fetches mid-run). Serve it from
  `127.0.0.1` (runner's built-in server) and drive:
  - timpim: headless, same flags as `speedometer_runner`, URL
    `…/?headless=1`-style auto-run; parse stdout JSON;
  - Chrome/Brave: `--headless=new --use-angle=metal --enable-gpu
    --ignore-gpu-blocklist --window-size=1100,900
    --force-device-scale-factor=1` + auto-start URL parameters,
    result read from the dumped DOM (`#result-number`) and, when
    available, the detailed JSON export;
  - Ladybird: `ladybird-driver --headless --profile-path <tmp>` +
    WebDriver (Selenium), mirroring
    `etc/ci/scenario/servo_speedometer.py` (click
    `.start-tests-button`, poll `benchmarkClient._hasResults`, read
    `_formattedJSONResult({modern: true})`, convert with the same
    `speedometer_to_bmf` logic so all four land in one BMF shape).

Repetitions: **5 scored runs per browser**, order rotated
(timpim→Chrome→Brave→Ladybird, then reverse, …) with a 30 s idle gap
between runs so thermal drift hits everyone equally. Report median
(primary), mean ± delta as the harness prints it, min/max, and every
subtest from the BMF. If the coefficient of variation of the 5 scores
exceeds 5%, add runs until it doesn't or report the instability as a
finding — never drop inconvenient runs.

## 4. Real pages (page load + memory)

Page set (fixed list, recorded with fetch date): `example.com`
(roadmap anchor), plus 9 real pages spanning the fork's claims —
a heavy news front page, a docs/reference page, a webmail-class SPA
shell, an image-heavy gallery (image-cache budget), a long article
(layout), a maps/WebGL page, and the team's own test pages where
Service Worker/Cache and IndexedDB paths are exercised. Live-network
runs are labelled as such; when replay matters more than freshness,
the same list can be served from WARC via the existing
`etc/ci/performance` pywb setup (Servo-continuity only).

Per page × browser: **7 cold** (fresh profile, caches empty) + **7
warm** (same profile, second load) navigations, sequential, rotated
browser order per round. Metrics from the page itself via a tiny
injected/collector probe (Navigation Timing `responseStart`,
`domContentLoadedEventEnd`, `loadEventEnd`; Paint Timing FCP; LCP via
`PerformanceObserver` where supported — unsupported is recorded as
`null`, not zero). Around each cold load: `/usr/bin/footprint`
(phys_footprint + peak, the roadmap's own metric) and
`/usr/bin/time -l` (wall, user+sys CPU, maximum RSS). Primary statistic
is the median; report cold and warm separately, always.

## 5. Video (Media Engine) and §6 Canvas (GPU)

Both suites use local probe pages served by the runner so all four
browsers execute byte-identical work. Each probe writes one JSON
object into `<pre id="result">` and POSTs it to the runner's
`/report` collector; a browser that cannot do either is recorded as
failed-to-report, never as zero.

**Video** (`support/bench/probes/video.html`): 1080p30 clips (H.264
and VP9, generated once outside the window with VideoToolbox per
house rules, hashes recorded), 10 s muted autoplay + seek to 50%.
Metrics: `getVideoPlaybackQuality()` (total/dropped frames) where
supported, `readyState`/event timeline, wall time to `canplay`,
process CPU seconds and footprint delta over the clip. timpim A/B:
default (hardware, `media_hardware_video_decoding_enabled` on) vs
`--pref media_hardware_video_decoding_enabled=false` (software kill
switch), verifying the decoder actually chosen from logs
(`vtdec_hw` "using hardware decoder" vs libav/`vp9dec`/`vp8dec`) —
the roadmap's element-level anchor is 0.95 s/116 MB hardware vs
1.78 s/222 MB software. Because headless timpim stalls after preroll
(roadmap caveat), timpim video runs headed (still one at a time);
headless numbers for the other three are labelled headless. VP8 is
the fallback control: no VideoToolbox path exists, so it must land
on software in timpim and still play.

**Canvas** (`support/bench/probes/canvas.html`): the roadmap's exact
scenes at 1024×768 — light = 2.5k circles, heavy = 15k circles + 1k
beziers (seeded PRNG, identical geometry everywhere) — measuring
rasterize + `getImageData` readback ms (median of 20 after 3 warm-up),
plus sampled-pixel checks (overlap/gradient/multiply/clearRect/text,
±2 tolerance vs timpim CPU backend) and a 5 s rAF fps run. timpim A/B:
default `dom_canvas_backend=vello_gpu` vs
`--pref dom_canvas_backend=vello_cpu`; anchors: light CPU 4.7/GPU
6.4 ms, heavy CPU 24.0/GPU 19.2 ms. First-GPU-canvas shader-compile
cost is measured separately (cold first scene) and excluded from the
steady-state median — both numbers reported.

## 7. Statistics, gates, and reporting

- One output directory per session:
  `support/bench/results/<UTC timestamp>-<short git rev>/` containing
  `env.json` (machine, OS, browser versions, binary hashes, loadavg,
  power/thermal, page-list date, Speedometer tag), raw per-run JSON,
  BMF files, and `summary.md`. Raw data is never edited; a rerun gets
  a new directory. Results dirs stay out of git unless the owner asks.
- Summary tables: for each suite one row per browser with median and
  the ratio vs timpim (`competitor / timpim`), plus timpim-timpim vs
  timpim-release-baseline. Scores where higher is better
  (Speedometer, fps) and latencies where lower is better are labelled;
  no blended "overall winner" number.
- Gates are **regression gates vs the previous timpim baseline**, not
  vs Chrome (the layout gap, roadmap E48, makes an absolute Chrome
  gate meaningless today): Speedometer median −3%, any real-page cold
  median +5%, example.com footprint +10 MB over the 108 MB anchor, or
  canvas/video A/B inverting (GPU slower than the recorded CPU anchor
  beyond noise) each block "integration accepted" until explained.
  The Chrome/Brave/Ladybird columns are the honest gap report.

## 8. Run order (the whole final session, strictly serial)

1. Pre-flight (§2). 2. Build (§1) — only if `target/timpim` is stale.
3. Cooldown to load gate. 4. S-continuity (baseline, then timpim).
5. S-cross ×5 rotated. 6. Real pages (cold rounds, then warm).
7. Video (H.264, VP9, VP8 control; timpim hardware/software A/B).
8. Canvas (GPU/CPU A/B + cross-browser). 9. Summary + gates (§7).
Estimated wall time ≈ 2.5–4 h; the runner can stop after any suite
(`--only`) and resume with a new results dir — partial sessions are
labelled partial in `summary.md`, never merged silently.

## 9. Known unresolved items (state them in every report)

- Pinned local Speedometer 3 clone (§3) and the 1080p probe clips
  (§5) must be fetched/generated once before the first real session;
  until then S-cross and video are protocol-only.
- Whether `servospeedometer.netlify.app` tracks Speedometer 3.x
  exactly is not asserted here; S-continuity is comparable only to
  itself and to Bencher history.
- Ladybird WebDriver completeness (LCP, playback quality) must be
  discovered at first run; missing APIs are `null` with a note.
- Headed-vs-headless asymmetry for timpim video (§5) is a known
  engine caveat, reported alongside the numbers until fixed.
