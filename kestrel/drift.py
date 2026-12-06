#!/usr/bin/env python3
"""Kestrel drift check: is what runs the same as the code? Run hourly on
Frankfurt by kestrel-drift.timer. Plain comparisons, no AI.

  drift.py            check, record, alert
  drift.py --dry-run  check and print; no record, no alert
  drift.py --test     self-test of the alert rules

Compares:
  - each exit's running release (/opt/kestrel/current) with the tip of
    branch kestrel, on the code that goes into the exit release (not the
    Apple apps, the ops scripts or docs)
  - the live Kestrel page on Chicago with its source (~/sites/kestrel)
  - each live disguise edge with kestrel/edge on branch kestrel
  - Chicago's scripts (~/kestrel-exit/kestrel) with Frankfurt's
A difference that lasts more than a day goes on the Problems list of the
Kestrel page (notify.sh) until it's gone. Results go to
/var/lib/kestrel/reports/latest-drift.json.
"""
import json
import os
import subprocess
import sys
import time

K = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(K)
REPORTS = "/var/lib/kestrel/reports"
STATE = os.path.join(REPORTS, "drift-state.json")
LATEST = os.path.join(REPORTS, "latest-drift.json")
BRANCH = "kestrel"
DAY = 86400
# what isn't part of the exit release: the Apple apps, ops scripts, CI, docs
NOT_RELEASE = [":!apps", ":!kestrel", ":!.github", ":!*.md"]
EDGE_FILES = ["server.mjs", "package.json", "package-lock.json"]
SSH = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]

# prints "<sha256>  <path>" for every file under a folder (skipping
# node_modules), or for the tracked files of a git checkout's subfolder
HASH_DIR = r"""cd "$1" && find . -path ./node_modules -prune -o -type f -print0 | sort -z | xargs -0 -r sha256sum"""
HASH_GIT = r"""cd "$1" && git ls-files -z -- "$2" | xargs -0 -r sha256sum"""


def run(cmd, host=None, args=(), timeout=60):
    """Runs a bash snippet here or on host; returns stdout or raises."""
    argv = ["bash", "-c", cmd, "_", *args]
    if host:
        quoted = " ".join("'" + a.replace("'", "'\\''") + "'" for a in argv)
        argv = [*SSH, host, quoted]
    return subprocess.run(argv, capture_output=True, text=True, timeout=timeout, check=True).stdout


def git(*a):
    return subprocess.run(["git", "-C", REPO, *a], capture_output=True, text=True, check=True).stdout.strip()


def hashes(out):
    return dict(reversed(l.split("  ", 1)) for l in out.splitlines() if "  " in l)


def differ(a, b):
    return sorted(p for p in set(a) | set(b) if a.get(p) != b.get(p))


def short(files, n=4):
    files = [f[2:] if f.startswith("./") else f for f in files]
    return ", ".join(files[:n]) + (f" and {len(files) - n} more" if len(files) > n else "")


def check_release(city, host):
    tip = git("rev-parse", "--short=12", BRANCH)
    cur = run('basename "$(readlink -f /opt/kestrel/current)"', host).strip()
    try:
        git("cat-file", "-e", f"{cur}^{{commit}}")
    except subprocess.CalledProcessError:
        return "drift", f"the {city} exit runs {cur}, which is not in the repo (branch {BRANCH} is at {tip})"
    changed = git("diff", "--name-only", cur, BRANCH, "--", ".", *NOT_RELEASE).splitlines()
    if not changed:
        return "ok", f"the {city} exit runs {cur}; branch {BRANCH} ({tip}) has no exit changes since"
    n = int(git("rev-list", "--count", f"{cur}..{BRANCH}") or 0)
    return "drift", f"the {city} exit runs {cur}, but branch {BRANCH} ({tip}, {n} commits on) changes {short(changed, 3)}"


def check_page():
    live = hashes(run(HASH_DIR, "chicago", ["/home/ubuntu/apps/hosted/kestrel"]))
    src = hashes(run(HASH_DIR, "chicago", ["/home/ubuntu/sites/kestrel"]))
    d = differ(live, src)
    return ("drift", f"the live Kestrel page differs from its source in {short(d)}") if d else ("ok", "the live page matches its source")


def check_edge(city, host, folder):
    repo = {}
    for f in EDGE_FILES:
        blob = subprocess.run(["git", "-C", REPO, "show", f"{BRANCH}:kestrel/edge/{f}"], capture_output=True, check=True).stdout
        repo[f] = __import__("hashlib").sha256(blob).hexdigest()
    out = run('cd "$1" && sha256sum -- "${@:2}" 2>/dev/null; true', host, [folder, *EDGE_FILES])
    live = {os.path.basename(p): h for p, h in hashes(out).items()}
    d = differ(live, repo)
    return ("drift", f"the {city} disguise edge differs from kestrel/edge in {short(d)}") if d else ("ok", f"the {city} edge matches kestrel/edge")


def check_scripts():
    here = hashes(run(HASH_GIT, None, [REPO, "kestrel"]))
    there = hashes(run(HASH_GIT, "chicago", ["/home/ubuntu/kestrel-exit", "kestrel"]))
    d = differ(here, there)
    return ("drift", f"Chicago's Kestrel scripts differ from Frankfurt's in {short(d)}") if d else ("ok", "Chicago's scripts match Frankfurt's")


CHECKS = {
    "release Frankfurt": lambda: check_release("Frankfurt", None),
    "release Chicago": lambda: check_release("Chicago", "chicago"),
    "page": check_page,
    "edge Chicago": lambda: check_edge("Chicago", "chicago", "/home/ubuntu/apps/hosted/kestrel-edge"),
    "edge Frankfurt": lambda: check_edge("Frankfurt", None, "/home/ubuntu/apps/hosted/kestrel-edge-fra"),
    "scripts": check_scripts,
}


def decide(results, state, now):
    """results: {key: (status, detail)}; state: {key: {since, opened}}.
    Returns ([(open|clear, key, text)], new state). A difference goes on the
    Problems list once it has lasted a day (its text kept current while it
    lasts); "unknown" leaves a key's record alone.

    >>> s = {}
    >>> ev, s = decide({"page": ("drift", "x")}, s, 0); ev, s
    ([], {'page': {'since': 0, 'opened': False}})
    >>> ev, s = decide({"page": ("drift", "x")}, s, 86399); ev
    []
    >>> ev, s = decide({"page": ("drift", "y")}, s, 86400); ev
    [('open', 'drift page', 'Kestrel drift check: y (for 1 day).')]
    >>> ev, s = decide({"page": ("unknown", "ssh failed")}, s, 9 * 86400); ev, s["page"]["since"]
    ([], 0)
    >>> ev, s = decide({"page": ("drift", "y")}, s, 9 * 86400); ev
    [('open', 'drift page', 'Kestrel drift check: y (for 9 days).')]
    >>> ev, s = decide({"page": ("ok", "fine")}, s, 10 * 86400); ev, s
    ([('clear', 'drift page', 'Kestrel drift check: back in step; fine.')], {})
    >>> ev, s = decide({"page": ("drift", "x")}, {}, 0)
    >>> ev, s = decide({"page": ("ok", "fine")}, s, 3600); ev, s
    ([], {})
    """
    state = dict(state)
    events = []
    for key, (status, detail) in results.items():
        rec = state.get(key)
        if status == "unknown":
            continue
        if status == "ok":
            if rec and rec.get("opened"):
                events.append(("clear", f"drift {key}", f"Kestrel drift check: back in step; {detail}."))
            state.pop(key, None)
            continue
        rec = dict(rec or {"since": now, "opened": False})
        age = now - rec["since"]
        if age >= DAY:
            days = age // DAY
            events.append(("open", f"drift {key}", f"Kestrel drift check: {detail} (for {days} day{'s' if days != 1 else ''})."))
            rec["opened"] = True
        state[key] = rec
    return events, state


def main():
    dry = "--dry-run" in sys.argv
    now = int(time.time())
    results = {}
    for key, fn in CHECKS.items():
        try:
            results[key] = fn()
        except Exception as e:  # can't reach a server or read a file: not drift
            err = getattr(e, "stderr", "") or str(e)
            results[key] = ("unknown", f"could not check: {str(err).strip()[:200]}")
    for key, (status, detail) in results.items():
        print(f"{status:8} {key}: {detail}")
    if dry:
        return
    try:
        state = json.load(open(STATE))
    except Exception:
        state = {}
    before = state
    events, state = decide(results, state, now)
    for what, key, text in events:
        print(what.upper(), key, text)
        if subprocess.run([os.path.join(K, "notify.sh"), f"--{what}", key, text], timeout=60).returncode != 0:
            # not recorded on the list: keep the old record, try again next hour
            k = key[len("drift "):]
            if k in before:
                state[k] = before[k]
            else:
                state.pop(k, None)
    for path, data in ((STATE, state), (LATEST, {"at": now, "results": {k: {"status": s, "detail": d} for k, (s, d) in results.items()}})):
        tmp = path + ".tmp"
        json.dump(data, open(tmp, "w"), indent=2)
        os.replace(tmp, path)


if __name__ == "__main__":
    if sys.argv[1:] == ["--test"]:
        import doctest
        r = doctest.testmod()
        print(r)
        sys.exit(1 if r.failed or not r.attempted else 0)
    main()
