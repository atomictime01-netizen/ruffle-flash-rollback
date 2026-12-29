import json, os, subprocess, time
from pathlib import Path
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent

REPO = HERE.parent.parent

ENGINES = ("chromium", "firefox")

TICK_MS = 1000 / 30

INPUT_DELAYS = (0, 1, 2)

DELAYS = ({"delay": {"delayMs": round(3 * TICK_MS, 1), "jitterMs": 20, "seed": 3}},
          {"delay": {"delayMs": round(2 * TICK_MS, 1), "jitterMs": 20, "seed": 7}})

def start_server(*args):
    proc = subprocess.Popen(["node", str(HERE / "server.mjs"), *args], stdout=subprocess.PIPE, text=True, cwd=REPO)
    line = proc.stdout.readline()
    if not line.startswith("READY "):
        proc.kill()
        raise RuntimeError("the server did not start")
    return proc, f"http://127.0.0.1:{line.split()[1]}/"

def launch(p, name):
    if name == "firefox":
        return p.firefox.launch(headless=True, firefox_user_prefs={"media.autoplay.default": 0})
    channel = "chromium" if os.path.exists(p.chromium.executable_path) else "chrome"
    return p.chromium.launch(headless=True, channel=channel, args=["--autoplay-policy=no-user-gesture-required"])

def open_page(browser, url):
    page = browser.new_context().new_page()
    page.errors = []
    page.on("pageerror", lambda e: page.errors.append(str(e)))
    page.on("console", lambda m: page.errors.append(m.text) if m.type == "error" else None)
    page.goto(url)
    page.wait_for_function("window.peer")
    return page

def connect(a, b):
    a.evaluate("sdp => peer.accept(sdp)", b.evaluate("sdp => peer.answer(sdp)", a.evaluate("peer.offer()")))
    for page in (a, b):
        page.wait_for_function("peer.isOpen()", timeout=15000)

def collect(pages, timeout_s, on_wait=lambda: None):
    end = time.time() + timeout_s
    results = [None] * len(pages)
    while None in results:
        if time.time() > end:
            raise TimeoutError(f"no result after {timeout_s} s: {[p.evaluate('peer.phase()') for p in pages]}")
        for i, page in enumerate(pages):
            if results[i] is None:
                results[i] = page.evaluate("peer.result()")
        on_wait()
        pages[0].wait_for_timeout(100)
    for page, result in zip(pages, results):
        result["pageErrors"] = page.errors
    return results

def print_verdict(name, check, note=""):
    print(f"{'PASS' if check.passed else 'FAIL'}  {name}{note}", flush=True)
    for row in check.rows:
        if not row["pass"]:
            print(f"      {row['check']}: {str(row['detail'])[:600]}", flush=True)
    for row in check.goals:
        if not row["met"]:
            print(f"      goal missed: {row['goal']}: {str(row['detail'])[:200]}", flush=True)

class Checks:
    """Facts that must hold (they decide `passed`), and goals for the speed, which are only reported."""

    def __init__(self):
        self.rows, self.goals = [], []
        self.replayed_ko = []  # per peer: how many of its rollbacks replayed frames of the KO; judged over all runs

    def __call__(self, name, ok, detail=""):
        self.rows.append({"check": name, "pass": bool(ok), "detail": detail})

    def goal(self, name, met, detail=""):
        self.goals.append({"goal": name, "met": bool(met), "detail": detail})

    @property
    def passed(self):
        return all(row["pass"] for row in self.rows)

def first_difference(a, b):
    """The first frame whose checksum differs, or None."""
    return next((f for f, (x, y) in enumerate(zip(a, b)) if x != y), None if len(a) == len(b) else min(len(a), len(b)))

def check_equal(check, peers, references, inputs, input_delay, live=False):
    """Both peers finished and are equal to the run without network, frame by frame. After a `live` match
    that run has replayed the inputs the match used; else it used the planned ones."""
    for i, r in enumerate(peers):
        check(f"peer {i} completed", r["status"] == "complete", r.get("error") or r["status"])
    if not all("final" in r for r in peers):
        return
    last_frame = inputs + input_delay
    want = references[str(input_delay)]["final"]
    if live:
        for i, r in enumerate(peers):
            given, used = r["keyboard"]["inputs"], [frame[i] for frame in want["appliedInputs"]]
            check(f"every input of player {i} was used once, moved by the input delay", used == [0] * input_delay + given and len(given) == inputs, [len(given), len(used)])
    else:
        plain = references["0"]["final"]
        check("the reference used every input once, moved by the input delay after neutral ones",
              want["appliedInputs"] == [[0, 0]] * input_delay + plain["appliedInputs"] and len(plain["appliedInputs"]) == inputs)
    for i, r in enumerate(peers):
        got = r["final"]
        check(f"peer {i} compared at frame {last_frame}", got["frame"] == want["frame"] == last_frame, got["frame"])
        check(f"peer {i} used the reference's inputs on every frame", got["appliedInputs"] == want["appliedInputs"],
              f"first other input: {first_difference(got['appliedInputs'], want['appliedInputs'])}")
        diff = first_difference(got["checksums"], want["checksums"])
        check(f"peer {i} all {last_frame + 1} frame checksums equal reference", diff is None and len(want["checksums"]) == last_frame + 1,
              f"first differing frame: {diff}")
        for key in ("memorySha256", "displayFp", "confirmedPcmSha256"):
            check(f"peer {i} {key} equals reference", got[key] == want[key], got[key])
        check(f"peer {i} every confirmed sound handed over once",
              r["sound"]["blocks"] == last_frame and not r["sound"]["duplicates"] and not r["sound"]["gaps"], r["sound"])
        check(f"peer {i} no desync, no page error", not r["pageErrors"] and not [e for e in r["events"] if e["type"] in ("DesyncDetected", "Disconnected")],
              r["pageErrors"])
        check(f"peer {i} rolled back at most {r['maxPrediction']} frames", (r["rollbacks"]["depth"].get("max") or 0) <= r["maxPrediction"], r["rollbacks"]["byDepth"])
        if len(peers) == 2:
            check(f"peer {i} heard from the other side that it is equal", r["differencesToPeer"] == [], r["differencesToPeer"])

def played(check, peers):
    """A peer that failed early has no numbers to judge."""
    ok = all("rollbacks" in r for r in peers)
    if not ok:
        check("both peers played", False, [r.get("error") or r["status"] for r in peers])
    return ok

def check_corrected(check, peers):
    for i, r in enumerate(peers if played(check, peers) else []):
        rb = r["rollbacks"]
        check(f"peer {i} had wrong predictions that changed the game and were corrected",
              rb["count"] > 0 and rb["wrongPredictions"] > 0 and rb["correctedFrames"] > 0, rb)

def check_delayed(check, peers):
    if not played(check, peers):
        return
    for i, r in enumerate(peers):
        waited = r["injectedDelayMs"]["measuredWait"]
        check(f"peer {i} connection delay really applied", waited["p50"] >= DELAYS[i]["delay"]["delayMs"], waited)
    if r["inputDelay"] == 0:
        check("a rollback of 2 frames or more", max(r["rollbacks"]["depth"].get("max", 0) for r in peers) >= 2, [r["rollbacks"]["byDepth"] for r in peers])

def check_trace(check, peer, inputs):
    """Every fifth frame corrects 2 or 3 frames in turn, also while the last frames are confirmed."""
    if played(check, [peer]):
        depths = peer["rollbacks"]["depths"]
        check("the fixed corrections, 2 and 3 frames in turn", len(depths) in (inputs // 5, inputs // 5 + 1) and
              all(depth == 2 + i % 2 for i, depth in enumerate(depths)), depths)

FIXTURE_INPUTS = 300

def fixture_scenarios():
    """name -> (input delay, extra config of peer 0, of peer 1)"""
    late = {"delay": {"delayMs": 330}}  # 8 frames are 267 ms
    table = {}
    for d in INPUT_DELAYS:
        table |= {
            f"no-delay-d{d}": (d, {}, {}),
            f"asymmetric-delay-d{d}": (d, *DELAYS),
            f"stall-d{d}": (d, {}, {"test": {"stall": {"frame": 100, "ms": 900}}}),
            # The first input arrives when the other peer already waits at the prediction limit.
            f"late-first-input-d{d}": (d, late, late),
            f"desync-d{d}": (d, {}, {"test": {"desyncAt": 60}}),
            f"silent-peer-d{d}": (d, {}, {"test": {"vanishAt": 80}}),
        }
    return table | {
        "one-way-delay-d0": (0, DELAYS[0], {}),
        "identity-mismatch": (0, {}, {"test": {"identity": {"guest": "another build"}}}),
        "input-delay-mismatch": (0, {}, {"inputDelay": 1}),
        "silent-at-start": (0, {}, {"test": {"vanishAt": 0}}),
        "closed-connection": (0, {}, {"test": {"closeAt": 80}}),
        "malformed-packet": (0, {}, {"test": {"junkAt": 50}}),
        "failed-start": (0, {}, {"test": {"failBoot": True}}),
    }

def check_stalled(check, peer, frame):
    """The packet cutoff is not the last confirmed input when the sender is ahead."""
    waits = [w for w in peer["forcedWaits"] if w["injectedFrame"] == frame]
    check("peer 1 reached the eight-frame prediction limit during the forced stall and resumed",
          len(waits) == 1 and waits[0]["frame"] >= frame and
          waits[0]["frame"] - waits[0]["confirmed"] == peer["maxPrediction"] == 8 and
          any(s["frame"] == waits[0]["frame"] and s["ms"] > 400 for s in peer["stalls"]),
          {"injected": waits, "completed": peer["stalls"]})

def check_refused(check, peers, field, values=None):
    """Both sides stopped before the match and named the one setting that differs, with both values."""
    for i, r in enumerate(peers):
        found = r.get("mismatches", [])
        check(f"peer {i} refused before the match and named the field", r["status"] == "rejected" and r["stage"] == "identity"
              and [m["field"] for m in found] == [field], found or r["status"])
        if values and found:
            check(f"peer {i} named both values", (found[0]["local"], found[0]["remote"]) == (values[i], values[1 - i]), found)

def judge_fixture(name, input_delay, peers, references):
    check = Checks()
    a, b = peers
    name = name.removesuffix(f"-d{input_delay}")
    if name in ("no-delay", "asymmetric-delay", "one-way-delay", "stall", "late-first-input"):
        check_equal(check, peers, references, FIXTURE_INPUTS, input_delay)
    if name in ("asymmetric-delay", "stall", "late-first-input"):
        check_corrected(check, peers)
    if name == "late-first-input":
        # The other one may start so much later that the first input reaches it in time.
        check("a peer waited at its first prediction limit", any(s["frame"] <= 8 + input_delay for r in peers for s in r["stalls"][:1]), [r["stalls"][:1] for r in peers])
    if name == "asymmetric-delay":
        check_delayed(check, peers)
    if name == "stall" and played(check, peers):
        check_stalled(check, b, 100)
        check("the interruption was noticed and ended", {"NetworkInterrupted", "NetworkResumed"} <= {e["type"] for e in b["events"]},
              [e["type"] for e in b["events"]])
        # GGRS refuses to advance once the last known input is maxPrediction frames back, so the first
        # guessed input is at most maxPrediction - 1 frames back.
        check("the rollback after it had the greatest possible depth", b["rollbacks"]["depth"]["max"] == b["maxPrediction"] - 1, b["rollbacks"]["byDepth"])
    if name == "desync":
        found = {e["frame"]: e for r in peers for e in r.get("events", []) if e["type"] == "DesyncDetected"}
        check("both peers stopped with 'desync'", a["status"] == b["status"] == "desync", [a["status"], b["status"]])
        check("the first differing frame is the right one", found and min(found) == 61, sorted(found)[:3])
    if name == "identity-mismatch":
        check_refused(check, peers, "guest")
    if name == "input-delay-mismatch":
        check_refused(check, peers, "inputDelay", (0, 1))
    if name in ("silent-peer", "closed-connection"):
        check("the other peer stopped by itself", a["status"] == "disconnected", a["status"])
        limit = 3000 + 500 if name == "silent-peer" else 1000
        check(f"within {limit} ms of the last packet", a.get("msSinceLastPacket", 1e9) < limit, a.get("msSinceLastPacket"))
        check("it never ran past the prediction window", a.get("stoppedAtFrame", 1e9) <= 80 + 8 + 1 + input_delay, a.get("stoppedAtFrame"))
    if name == "silent-at-start":
        check("the other peer gave up after 10 s", a["status"] == "disconnected" and a["stoppedAtFrame"] == 0 and 9900 < a["playedMs"] < 11000, [a["status"], a.get("playedMs")])
    if name == "malformed-packet":
        check("the receiver stopped and named the reason", a["status"] == "error" and "not a GGRS packet" in a["error"], a.get("error") or a["status"])
        check("the sender stopped too", b["status"] == "disconnected", b["status"])
    if name == "failed-start":
        check("the failing peer named the reason", b["status"] == "error" and "cannot start" in b["error"], b.get("error") or b["status"])
        check("the other peer did not wait for its time-out", a["status"] == "error" and "the channel closed" in a["error"], a.get("error") or a["status"])
    return check

def run_fixture(p, out):
    server, url = start_server()
    report = {"game": "fixture", "inputs": FIXTURE_INPUTS, "scenarios": {}}
    try:
        browsers = [launch(p, name) for name in ENGINES]
        report["browsers"] = {n: b.version for n, b in zip(ENGINES, browsers)}
        base = {"game": "fixture", "inputs": FIXTURE_INPUTS, "deadlineMs": 40000}
        references = {}
        for d in INPUT_DELAYS:
            page = open_page(browsers[0], url)
            page.evaluate("c => peer.start(c)", {**base, "inputDelay": d, "reference": True})
            references[str(d)] = page
        references = {d: collect([page], 20)[0] for d, page in references.items()}
        for name, browser in zip(ENGINES, browsers):
            page = open_page(browser, url)
            page.evaluate("c => peer.start(c)", {**base, "inputDelay": 0, "trace": True})
            [peer] = collect([page], 40)
            check = Checks()
            check_equal(check, [peer], references, FIXTURE_INPUTS, 0)
            check_trace(check, peer, FIXTURE_INPUTS)
            report["scenarios"][f"trace-{name}"] = {"pass": check.passed, "checks": check.rows, "goals": check.goals, "peers": [peer]}
            print_verdict(f"trace-{name}", check)
            page.close()
        # The scenarios do not depend on each other and need little CPU, so eight run side by side.
        table = list(fixture_scenarios().items())
        for some in (table[i:i + 8] for i in range(0, len(table), 8)):
            running = []
            for name, (input_delay, *overrides) in some:
                pages = [open_page(b, url) for b in browsers]
                connect(*pages)
                for player, (page, extra) in enumerate(zip(pages, overrides)):
                    page.evaluate("c => peer.start(c)", {**base, "player": player, "inputDelay": input_delay, "delay": {}, **extra})
                running.append((name, input_delay, pages))
            for name, input_delay, pages in running:
                peers = collect(pages, 60)
                check = judge_fixture(name, input_delay, peers, references)
                report["scenarios"][name] = {"pass": check.passed, "checks": check.rows, "goals": check.goals, "peers": peers}
                print_verdict(name, check)
                for page in pages:
                    page.close()
        report["references"] = references
    finally:
        server.kill()
    report["pass"] = all(s["pass"] for s in report["scenarios"].values())
    out.write_text(json.dumps(report))
    return report["pass"]

with sync_playwright() as p:
    raise SystemExit(0 if run_fixture(p, REPO/"target/fixture.json") else 1)
