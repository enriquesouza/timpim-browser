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
- **CSS.** `-webkit-line-clamp` clamps, `text-overflow: ellipsis` shows its
  ellipsis, and an inline SVG takes the page's `color`, `visibility` and
  `opacity`. Stylo is vendored under `third_party/stylo` for the first.
- **Tabs.** A tab hidden for a minute is discarded and its memory given back
  to the system; it loads again when it is shown.
- **Media.** Media Source Extensions play and seek, and audio reaches the
  speakers on macOS.
- **WebGL** keeps its context across resizes.
- **On macOS**, `system-ui` is San Francisco.

The product calls itself `timpim` (`app.timpim.browser`) and keeps its profile
apart from Servo's. Its home page is <https://enriquesouza.github.io/timpim/>.

## What is missing

The author holds the browser to the most demanding sites, and it is not there
yet. Known gaps, among others:

- no Service Worker, no Cache API, no Web Animations beyond a shell;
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

The line of development is the branch `alugue-main`; `main` is Servo's.

[getting]: https://book.servo.org/building/getting-the-code.html
[building]: https://book.servo.org/building/building.html
