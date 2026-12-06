#!/usr/bin/env python3
"""Which exit-watch alerts to send (watch.sh), from the last two checks.

  watch_alerts.py <watch.jsonl> <watch-down.json> <city>

Each change goes on the Problems list of the Kestrel page (notify.sh); one
that couldn't be recorded is tried again at the next check. Two checks in a row (10
minutes) decide:
  - nothing answers (direct and disguised both fail): the exit is down
  - only the disguised path fails, or only the direct one: that path is down
    (devices on that path, e.g. Always disguise, are stranded even though the
    exit itself answers)
Each is reported once, and so is its recovery. watch-down.json remembers
what was reported: {"<city>": since, "<city> disguised": since, ...}.
"""
import json
import os
import subprocess
import sys

TEST = """
>>> rows = lambda *p: [{"at": 600 * i, "direct": d, "disguised": g} for i, (d, g) in enumerate(p)]
>>> decide(rows((True, True), (True, False)), {}, "Chicago")[0]
[]
>>> m, down = decide(rows((True, False), (True, False)), {}, "Chicago"); m
['Kestrel exit watch: the disguised path to the Chicago exit has failed for 10 minutes; the direct path works. Devices set to Always disguise cannot connect to Chicago.']
>>> sorted(down)
['Chicago disguised']
>>> decide(rows((True, False), (True, False)), down, "Chicago")[0]
[]
>>> m, down = decide(rows((True, False), (True, True)), down, "Chicago"); m, down
(['Kestrel exit watch: the disguised path to the Chicago exit works again (down about 10 minutes).'], {})
>>> decide(rows((False, True), (False, True)), {}, "Chicago")[0]
['Kestrel exit watch: the direct path to the Chicago exit has failed for 10 minutes; the disguised path works. Devices fall back to the disguise or the other exit.']
>>> m, down = decide(rows((False, False), (False, False)), {}, "Chicago"); m
['Kestrel exit watch: the Chicago exit has not answered a device handshake for 10 minutes. Devices fail over to the other exit.']
>>> m, down = decide(rows((False, False), (True, True)), down, "Chicago"); m, down
(['Kestrel exit watch: the Chicago exit answers again (down about 10 minutes).'], {})
>>> decide(rows((False, None), (False, None)), {}, "Chicago")[0]
['Kestrel exit watch: the Chicago exit has not answered a device handshake for 10 minutes. Devices fail over to the other exit.']
>>> decide(rows((True, None), (True, None)), {}, "Chicago")[0]
[]

The disguise fails first, then the whole exit; it comes back in one go:
>>> m, down = decide(rows((True, False), (True, False)), {}, "Chicago")
>>> m, down = decide(rows((True, False), (False, False)), down, "Chicago"); m
[]
>>> m, down = decide(rows((False, False), (False, False)), down, "Chicago"); m
['Kestrel exit watch: the Chicago exit has not answered a device handshake for 10 minutes. Devices fail over to the other exit.']
>>> m, down = decide(rows((False, False), (True, True)), down, "Chicago"); m, down
(['Kestrel exit watch: the Chicago exit answers again (down about 10 minutes).', 'Kestrel exit watch: the disguised path to the Chicago exit works again (down about 10 minutes).'], {})

The older one-key record (before per-path alerts) still clears:
>>> decide(rows((False, False), (True, None)), {"Chicago": 0}, "Chicago")
(['Kestrel exit watch: the Chicago exit answers again (down about 10 minutes).'], {})
"""
__test__ = {"decide": TEST}


def decide(rows, down, city):
    """The texts only (for the tests above)."""
    ev, down = events(rows, down, city)
    return [e[2] for e in ev], down


def events(rows, down, city):
    """rows: this city's checks, oldest first. Returns ([(open|clear, key,
    text)], new down). Keys: "<city>" for the exit, "<city> <path>"."""
    down = dict(down)
    last2 = rows[-2:]
    msgs = []
    if not last2:
        return msgs, down
    latest = last2[-1]
    two = len(last2) == 2

    def mins(since):
        return (latest["at"] - since) // 60

    exit_down = two and not any(r["direct"] or r["disguised"] for r in last2)
    # a path only counts as down on its own while the exit still answers
    direct_down = two and not exit_down and all(r["direct"] is False for r in last2)
    disguised_down = two and not exit_down and all(r["disguised"] is False for r in last2)
    answers = bool(latest["direct"] or latest["disguised"])

    if exit_down and city not in down:
        down[city] = last2[0]["at"]
        msgs.append(("open", city, f"Kestrel exit watch: the {city} exit has not answered a device handshake for 10 minutes. Devices fail over to the other exit."))
    elif city in down and answers:
        msgs.append(("clear", city, f"Kestrel exit watch: the {city} exit answers again (down about {mins(down.pop(city))} minutes)."))

    for path, failing, other, effect in (
        ("disguised", disguised_down, "direct", "Devices set to Always disguise cannot connect to"),
        ("direct", direct_down, "disguised", "Devices fall back to the disguise or the other exit."),
    ):
        key = f"{city} {path}"
        if failing and key not in down:
            down[key] = last2[0]["at"]
            tail = f"{effect} {city}." if path == "disguised" else effect
            msgs.append(("open", key, f"Kestrel exit watch: the {path} path to the {city} exit has failed for 10 minutes; the {other} path works. {tail}"))
        elif key in down and latest[path]:
            msgs.append(("clear", key, f"Kestrel exit watch: the {path} path to the {city} exit works again (down about {mins(down.pop(key))} minutes)."))
    return msgs, down


def main():
    log, down_file, city = sys.argv[1:4]
    rows = [json.loads(l) for l in open(log) if l.strip()]
    mine = [r for r in rows if r["target"] == city]
    try:
        down = json.load(open(down_file))
    except Exception:
        down = {}
    before = dict(down)
    evs, down = events(mine, down, city)
    notify = os.path.join(os.path.dirname(os.path.abspath(__file__)), "notify.sh")
    for what, key, text in evs:
        print(what.upper(), key, text)
        # not recorded on the list: try again next check
        if subprocess.run([notify, f"--{what}", f"watch {key}", text], timeout=60).returncode != 0:
            print("note: could not record it; trying again next check")
            if key in before:
                down[key] = before[key]
            else:
                down.pop(key, None)
    tmp = down_file + ".tmp"
    json.dump(down, open(tmp, "w"))
    os.replace(tmp, down_file)


if __name__ == "__main__":
    if sys.argv[1:] == ["--test"]:
        import doctest
        failed, _ = doctest.testmod()
        sys.exit(1 if failed else 0)
    main()
