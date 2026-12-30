#!/usr/bin/env python3
# Serial post-integration benchmark runner: timpim x Chrome x Brave x Ladybird.
# Protocol: docs/timpim-benchmark-protocol.md. ONE heavy job at a time:
# flock + loadavg gate + strictly sequential subprocesses. No parallelism.
import argparse, fcntl, json, os, statistics, subprocess, sys, tempfile, time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

ROOT = Path(__file__).resolve().parents[2]
BENCH = Path(__file__).resolve().parent
CHROMIUM_FLAGS = ["--headless=new", "--use-angle=metal", "--enable-gpu",
                  "--ignore-gpu-blocklist", "--window-size=1100,900",
                  "--force-device-scale-factor=1", "--no-first-run",
                  "--disable-extensions"]  # Metal GPU only; never SwiftShader/--disable-gpu
BROWSERS = {
    "timpim": ROOT / "target/timpim/servoshell",
    "timpim-release": ROOT / "target/release/servoshell",
    "chrome": Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
    "brave": Path("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
    "ladybird-driver": Path("/Applications/Ladybird.app/Contents/MacOS/ladybird-driver"),
}
REPORTS: list[dict] = []


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=str(BENCH), **kw)

    def do_POST(self):
        if self.path == "/report":
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            try:
                REPORTS.append(json.loads(body))
            except json.JSONDecodeError:
                REPORTS.append({"probe": "unparseable", "raw": body[:200].decode("utf-8", "replace")})
            self.send_response(204); self.end_headers()
        else:
            self.send_response(404); self.end_headers()

    def log_message(self, *a):
        pass


def sh(cmd: list[str], timeout: int = 60) -> str:
    return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout).stdout.strip()


def preflight(max_load: float, dry: bool) -> dict:
    env = {"loadavg": os.getloadavg(),
           "git_rev": sh(["git", "rev-parse", "HEAD"], 10) if (ROOT / ".git").exists() else None,
           "git_dirty": sh(["git", "status", "--porcelain"], 20) if (ROOT / ".git").exists() else None,
           "power": sh(["pmset", "-g", "batt"], 10),
           "versions": {}, "binaries": {}}
    for name, path in BROWSERS.items():
        env["binaries"][name] = {"path": str(path), "exists": path.exists(),
                                 "sha256": sh(["shasum", "-a", "256", str(path)], 120).split()[0] if path.exists() else None}
    for name in ("chrome", "brave"):
        if BROWSERS[name].exists():
            env["versions"][name] = sh([str(BROWSERS[name]), "--version"], 20)
    busy = sh(["pgrep", "-fl", "rustc|cargo build|Google Chrome|Brave Browser|ladybird"], 10)
    env["busy_processes"] = busy
    if not dry:
        if env["loadavg"][0] >= max_load:
            sys.exit(f"PREFLIGHT FAIL: loadavg1 {env['loadavg'][0]:.2f} >= {max_load} (1 heavy job rule)")
        if busy:
            sys.exit(f"PREFLIGHT FAIL: heavy/browser processes alive:\n{busy}")
        if "AC Power" not in env["power"]:
            sys.exit("PREFLIGHT FAIL: not on AC power")
    return env


def rotated(names: list[str], rounds: int):
    for r in range(rounds):
        order = names if r % 2 == 0 else list(reversed(names))
        for n in order:
            yield r, n


def servo_cmd(binary: Path, url: str, profile: Path, extra_prefs: list[str], headed: bool) -> list[str]:
    cmd = [str(binary), url, "--pref", "dom_allow_scripts_to_close_windows",
           "--window-size=1100x900", "--device-pixel-ratio=1.0",
           f"--config-dir={profile}"]
    for p in extra_prefs:
        cmd += ["--pref", p]
    if not headed:
        cmd.append("--headless")  # same shape as speedometer_runner (testing_commands.py:791)
    return cmd


def run_timed(cmd: list[str], timeout: int) -> dict:
    t0 = time.monotonic()
    try:
        r = subprocess.run(["/usr/bin/time", "-l", *cmd], capture_output=True, text=True, timeout=timeout)
        wall, out, err, rc = time.monotonic() - t0, r.stdout, r.stderr, r.returncode
    except subprocess.TimeoutExpired as e:
        wall, out, err, rc = time.monotonic() - t0, (e.stdout or b"").decode("utf-8", "replace"), "TIMEOUT", -1
    rss = None
    for line in err.splitlines():
        if "maximum resident set size" in line:
            rss = int(line.split()[0])
    return {"wall_s": round(wall, 2), "max_rss_bytes": rss, "rc": rc,
            "stdout_tail": out[-4000:], "stderr_tail": err[-2000:]}


def probe_run(browser: str, url: str, out_dir: Path, label: str, prefs: list[str], headed: bool) -> dict:
    before = len(REPORTS)
    with tempfile.TemporaryDirectory(prefix="timpim-bench-") as td:
        if browser.startswith("timpim"):
            res = run_timed(servo_cmd(BROWSERS[browser], url, Path(td), prefs, headed), 180)
        elif browser in ("chrome", "brave"):
            cmd = [str(BROWSERS[browser]), *CHROMIUM_FLAGS, f"--user-data-dir={td}",
                   "--virtual-time-budget=60000", "--dump-dom", url]
            res = run_timed(cmd, 180)
            if len(REPORTS) == before and '"probe"' in res["stdout_tail"]:
                try:
                    REPORTS.append(json.loads(res["stdout_tail"][res["stdout_tail"].index('{"probe"'):]))
                except Exception:
                    pass
        else:  # ladybird: WebDriver path is protocol §3/§4; runner records the gap honestly
            res = {"wall_s": 0, "max_rss_bytes": None, "rc": -2,
                   "stdout_tail": "", "stderr_tail": "ladybird needs ladybird-driver WebDriver session (protocol §3)"}
    report = REPORTS[before] if len(REPORTS) > before else None
    rec = {"browser": browser, "label": label, "prefs": prefs, "headed": headed, **res, "report": report}
    (out_dir / f"{label}-{browser}-{int(time.time())}.json").write_text(json.dumps(rec, indent=2))
    return rec


def summarize(records: list[dict]) -> str:
    lines = ["# timpim benchmark session (partial data is labelled in the JSON files)", ""]
    groups: dict[str, list[float]] = {}
    for r in records:
        rep = r.get("report") or {}
        for key in ("light_2500_circles", "heavy_15000_circles_1000_beziers"):
            if isinstance(rep.get(key), dict):
                groups.setdefault(f"canvas {key} median_ms [{r['browser']}]", []).append(rep[key]["median_ms"])
        if rep.get("probe") == "video":
            groups.setdefault(f"video wall_ms {rep.get('src')} [{r['browser']}]", []).append(rep.get("wall_ms") or 0)
    for k, vals in sorted(groups.items()):
        vals = [v for v in vals if v]
        if vals:
            lines.append(f"- {k}: median={statistics.median(vals)} n={len(vals)} values={vals}")
    lines.append("\nGates (protocol §7) are evaluated by a human against the previous timpim baseline in this directory's JSON; the runner never edits raw data.")
    return "\n".join(lines) + "\n"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--only", choices=["speedometer", "pages", "video", "canvas", "all"], default="all")
    ap.add_argument("--rounds", type=int, default=5, help="scored repetitions (protocol: 5 Speedometer/canvas/video, 7 pages)")
    ap.add_argument("--max-load", type=float, default=4.0)
    ap.add_argument("--gap-s", type=int, default=30, help="idle seconds between runs (thermal fairness)")
    ap.add_argument("--dry-run", action="store_true", help="print plan + env, launch nothing")
    args = ap.parse_args()

    lock_path = Path(tempfile.gettempdir()) / "timpim-bench.lock"
    lock = open(lock_path, "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(f"Another bench/heavy job holds {lock_path}; 1-heavy-job rule (protocol §2).")

    env = preflight(args.max_load, args.dry_run)
    plan = {"only": args.only, "rounds": args.rounds,
            "speedometer_local": (BENCH / "Speedometer").exists(),
            "suites": ["S-continuity: ./mach test-speedometer (release baseline, then timpim)",
                       "S-cross: pinned local Speedometer 3 for all four (skipped if clone missing)",
                       "pages: protocol §4 list, 7 cold + 7 warm, footprint + time -l",
                       "video: probes/video.html H.264/VP9/VP8, timpim HW vs SW pref A/B (headed)",
                       "canvas: probes/canvas.html, timpim vello_gpu vs vello_cpu pref A/B"]}
    print(json.dumps({"env": env, "plan": plan}, indent=2, default=str))
    if args.dry_run:
        return

    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    out_dir = BENCH / "results" / f"{stamp}-{(env['git_rev'] or 'nogit')[:9]}"
    out_dir.mkdir(parents=True)
    (out_dir / "env.json").write_text(json.dumps(env, indent=2, default=str))
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}"
    records: list[dict] = []
    four = ["timpim", "chrome", "brave", "ladybird"]

    if args.only in ("speedometer", "all"):
        for bname, prof in (("timpim-release", "release"), ("timpim", "timpim")):
            if BROWSERS[bname].exists():
                rec = run_timed(["./mach", "test-speedometer", "--bin", str(BROWSERS[bname]),
                                 "--profile", prof, "--bmf-output", str(out_dir / f"speedometer-{prof}.json")], 300)
                rec.update(browser=bname, label="speedometer-continuity", prefs=[], headed=False, report=None)
                records.append(rec); time.sleep(args.gap_s)
        if not plan["speedometer_local"]:
            (out_dir / "speedometer-cross-SKIPPED.txt").write_text(
                "Pinned local Speedometer clone missing at support/bench/Speedometer (protocol §3/§9).\n")
    if args.only in ("canvas", "all"):
        for rnd, b in rotated(four, args.rounds):
            records.append(probe_run(b, f"{base}/probes/canvas.html", out_dir, f"canvas-r{rnd}", [], False))
            time.sleep(args.gap_s)
        for backend in ("vello_gpu", "vello_cpu"):
            records.append(probe_run("timpim", f"{base}/probes/canvas.html", out_dir,
                                     f"canvas-ab-{backend}", [f"dom_canvas_backend={backend}"], False))
            time.sleep(args.gap_s)
    if args.only in ("video", "all"):
        for clip in ("clip-h264.mp4", "clip-vp9.webm", "clip-vp8.webm"):
            if not (BENCH / "probes" / clip).exists():
                (out_dir / f"video-{clip}-MISSING.txt").write_text("Probe clip not generated yet (protocol §5/§9).\n")
                continue
            for rnd, b in rotated(four, args.rounds):
                records.append(probe_run(b, f"{base}/probes/video.html?src={clip}", out_dir,
                                         f"video-{clip}-r{rnd}", [], b == "timpim"))
                time.sleep(args.gap_s)
            records.append(probe_run("timpim", f"{base}/probes/video.html?src={clip}", out_dir,
                                     f"video-{clip}-sw-ab", ["media_hardware_video_decoding_enabled=false"], True))
            time.sleep(args.gap_s)
    if args.only in ("pages", "all"):
        (out_dir / "pages-NOTE.txt").write_text(
            "Real-page rounds follow protocol §4 (fixed dated page list, 7 cold + 7 warm, "
            "footprint + /usr/bin/time -l). Fill PAGES in a session config before enabling; "
            "live-network variance must be labelled in summary.md.\n")
    (out_dir / "summary.md").write_text(summarize(records))
    print(f"Results: {out_dir}")


if __name__ == "__main__":
    main()
