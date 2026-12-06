#!/usr/bin/env python3
"""Kestrel's problem list: what its automation found, for the Problems
section of the Kestrel page (state.py reads it from both exits). Nothing here
pushes to a phone or wakes an agent; the owner sees it when they look.

  problems.py open <key> <text>    a problem started (or its text changed)
  problems.py clear <key> <text>   it's over (no-op unless it was open)
  problems.py note <text>          something that happened once (a failed deploy)
  problems.py list                 the list as JSON

Kept in /var/lib/kestrel/reports/problems.json: open problems until they
clear, cleared ones and notes for 14 days.
"""
import fcntl
import json
import os
import sys
import time

PATH = os.environ.get("KESTREL_PROBLEMS", "/var/lib/kestrel/reports/problems.json")
KEEP = 14 * 86400


def load():
    """The list; a missing file is an empty list, an unreadable one an error
    (never silently replaced)."""
    try:
        f = open(PATH)
    except FileNotFoundError:
        return []
    with f:
        return json.load(f)


def update(fn):
    with open(PATH + ".lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        items = fn(load())
        now = time.time()
        items = [p for p in items if not p.get("cleared") or now - p["cleared"] < KEEP]
        tmp = PATH + ".tmp"
        json.dump(items, open(tmp, "w"), indent=1)
        os.replace(tmp, PATH)


def main(argv):
    now = int(time.time())
    cmd = argv[0] if argv else ""
    if cmd == "list":
        print(json.dumps(load()))
    elif cmd == "open" and len(argv) == 3:
        key, text = argv[1], argv[2]

        def f(items):
            cur = next((p for p in items if p["key"] == key and not p.get("cleared")), None)
            if cur:
                cur["text"] = text
            else:
                items.append({"key": key, "text": text, "since": now})
            return items
        update(f)
    elif cmd == "clear" and len(argv) == 3:
        key, text = argv[1], argv[2]

        def f(items):
            for p in items:
                if p["key"] == key and not p.get("cleared"):
                    p["cleared"], p["cleared_text"] = now, text
            return items
        update(f)
    elif cmd == "note" and len(argv) == 2:
        update(lambda items: items + [{"key": f"note-{now}", "text": argv[1], "since": now, "cleared": now, "note": True}])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
