#!/usr/bin/env python3
"""Kestrel expiry reminders. Run daily on Frankfurt by kestrel-expiry.timer.

  expiry.py            read the dates, record, remind
  expiry.py --dry-run  read the dates and print; record nothing
  expiry.py --test     self-test of the certificate list parser

Dates come from GitHub (the private kestrel repo, through gh):
  - the iPhone TestFlight build: the newest "Upload to TestFlight" step that
    succeeded in the apple workflow; TestFlight builds expire 90 days later
  - the signing certificates: the newest run of the certs workflow, which
    lists the team's certificates with their expiry dates (Apple's own list).
    Two matter: CI's development certificate ("Created via API", builds the
    iPhone app) and the Developer ID certificate (signs the Mac app)
When GitHub can't be read, the last dates read are used (then the ones
written below, read on Dec 6, 2026). From 14 days before a date it is on the
Problems list of the Kestrel page (notify.sh), with the days left, until a
new date is read. Results go to /var/lib/kestrel/reports/latest-expiry.json.
"""
import datetime as dt
import json
import os
import re
import subprocess
import sys

K = os.path.dirname(os.path.abspath(__file__))
REPORTS = "/var/lib/kestrel/reports"
STATE = os.path.join(REPORTS, "expiry-state.json")
LATEST = os.path.join(REPORTS, "latest-expiry.json")
GH = os.path.expanduser("~/.local/bin/gh")
REPO = "mandipadk/kestrel"
WARN = 14
TESTFLIGHT_DAYS = 90
# read on Dec 6, 2026 from the same sources (apple run 47549757134, certs run 39105595224)
KNOWN = {
    "testflight": "2027-03-05",
    "ci-dev-cert": "2027-10-18",
    "devid-cert": "2027-02-01",
}
WHAT = {
    "testflight": ("the iPhone TestFlight build", "After that the iPhone app won't open until a new build is sent to TestFlight."),
    "ci-dev-cert": ("CI's iPhone development certificate", "After that CI can't build the iPhone app until it has a new one."),
    "devid-cert": ("the Developer ID certificate that signs the Mac app", "After that new Mac builds and updates can't be signed; installed copies keep working."),
}


def gh(*a, timeout=60):
    return subprocess.run([GH, *a], capture_output=True, text=True, timeout=timeout, check=True).stdout


def read_testflight():
    runs = json.loads(gh("api", f"repos/{REPO}/actions/workflows/apple.yml/runs?per_page=20"))["workflow_runs"]
    for r in runs:  # newest first
        jobs = json.loads(gh("api", f"repos/{REPO}/actions/runs/{r['id']}/jobs"))["jobs"]
        for j in jobs:
            for s in j.get("steps") or []:
                if s["name"] == "Upload to TestFlight" and s["conclusion"] == "success":
                    up = dt.datetime.fromisoformat(s["completed_at"].replace("Z", "+00:00"))
                    return (up + dt.timedelta(days=TESTFLIGHT_DAYS)).date().isoformat(), f"uploaded {up:%Y-%m-%d} (apple run {r['id']})"
    raise RuntimeError("no successful TestFlight upload in the last 20 apple runs")


CERT_LINE = re.compile(r"\b([A-Z0-9]{10})\s+([A-Z_]+)\s+(\d{4}-\d{2}-\d{2})\s+(.+?)\s*$")


def parse_certs(log):
    """The certs workflow's listing -> {ci-dev-cert, devid-cert}: latest expiry of each kind.

    >>> parse_certs("certs\\tCertificates\\t2026-10-18T06:52:57Z GN49F4MBN4  DEVELOPER_ID_APPLICATION     2027-02-01  Developer ID Application: A B  (A B)\\n"
    ...             "certs\\tCertificates\\t2026-10-18T06:52:57Z RHXPQ8WKP4  DEVELOPMENT                  2027-10-18  Apple Development: Created via API  (Created via API)\\n"
    ...             "certs\\tCertificates\\t2026-10-18T06:52:57Z DBNGUBMDZD  DEVELOPMENT                  2027-02-22  Apple Development: A B  (A B)\\n")
    {'devid-cert': '2027-02-01', 'ci-dev-cert': '2027-10-18'}
    """
    found = {}
    for line in log.splitlines():
        m = CERT_LINE.search(line)
        if not m:
            continue
        _, kind, date, name = m.groups()
        key = "devid-cert" if kind == "DEVELOPER_ID_APPLICATION" else "ci-dev-cert" if kind == "DEVELOPMENT" and "Created via API" in name else None
        if key and date > found.get(key, ""):
            found[key] = date
    return found


def read_certs():
    runs = json.loads(gh("api", f"repos/{REPO}/actions/workflows/certs.yml/runs?per_page=10&status=success"))["workflow_runs"]
    if not runs:
        raise RuntimeError("no successful certs run")
    r = runs[0]
    found = parse_certs(gh("run", "view", "-R", REPO, str(r["id"]), "--log", timeout=120))
    return {k: (v, f"Apple's list in certs run {r['id']} ({r['created_at'][:10]})") for k, v in found.items()}


def nice(date):
    d = dt.date.fromisoformat(date)
    return f"{d:%b} {d.day}, {d.year}"


def main():
    dry = "--dry-run" in sys.argv
    today = dt.datetime.now(dt.timezone.utc).date()
    try:
        state = json.load(open(STATE))
    except Exception:
        state = {}
    last = state.get("dates", {})
    dates, notes = {}, {}
    readers = [("testflight", lambda: {"testflight": read_testflight()}), ("certs", read_certs)]
    for name, fn in readers:
        try:
            for k, (v, src) in fn().items():
                dates[k], notes[k] = v, src
        except Exception as e:
            err = getattr(e, "stderr", "") or str(e)
            print(f"note: could not read {name} from GitHub: {str(err).strip()[:200]}")
    for k in KNOWN:
        if k not in dates:
            dates[k] = last.get(k, KNOWN[k])
            notes[k] = "last known date (GitHub not readable)"
    events = []
    for k, date in sorted(dates.items(), key=lambda x: x[1]):
        left = (dt.date.fromisoformat(date) - today).days
        print(f"{k:12} {date}  {left:4} days  {notes[k]}")
        what, then = WHAT[k]
        if left <= WARN:
            when = "has expired" if left < 0 else "expires today" if left == 0 else f"expires on {nice(date)} (in {left} day{'s' if left != 1 else ''})"
            events.append(("open", f"expiry {k}", f"Kestrel reminder: {what} {when}. {then}"))
        else:
            events.append(("clear", f"expiry {k}", f"Kestrel reminder: {what} now runs until {nice(date)}."))
    if dry:
        for e in events:
            if e[0] == "open":
                print("WOULD LIST", e[2])
        return
    listed = set(state.get("listed", []))
    for what, key, text in events:
        if what == "clear" and key not in listed:
            continue
        ok = subprocess.run([os.path.join(K, "notify.sh"), f"--{what}", key, text], timeout=60).returncode == 0
        if ok and what == "open":
            listed.add(key)
        elif ok:
            listed.discard(key)
    state = {"dates": dates, "listed": sorted(listed)}
    for path, data in ((STATE, state), (LATEST, {"at": today.isoformat(), "dates": dates, "sources": notes})):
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
