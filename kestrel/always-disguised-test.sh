#!/bin/bash
# Kestrel: "Always disguise" never strands a device. Runs a client the way a
# device does (the watch's probe key, a SOCKS port) against each live exit
# that has a disguised address:
#   1. always disguised, but its exit list has no disguised address (a device
#      set up from an old code): it must connect directly, and say why;
#   2. always disguised with the real disguised address: it must connect over it;
#   3. always disguised, every name lookup hangs (what a lookup inside the
#      Apple tunnel does before the link is up), but the addresses the tunnel
#      looks up beforehand are given: it must still connect over the disguise;
#   4. always disguised and pinned to this exit, which has no disguised
#      address on the device while the other exit has one: direct, not stuck.
# --control <old client>: cases 1 and 3 must fail with a client from before
# the fix, for the reason each case is about (read from its log).
#
#   always-disguised-test.sh <client> [--control <old client>]
set -uo pipefail
CLIENT=${1:?usage: always-disguised-test.sh <client> [--control <old client>]}
CONTROL=""
[[ ${2:-} == --control ]] && CONTROL=${3:?--control needs a client}
STATE=/var/lib/kestrel
WORK=$(mktemp -d)
PIDS=()
BLACKHOLE=""
cleanup() {
  for p in ${PIDS[@]+"${PIDS[@]}"}; do kill "$p" 2>/dev/null; done
  # clients run as root under sudo, and the silent resolver: stop them by name
  sudo -n pkill -f -- "--config $WORK/" 2>/dev/null
  # by name: sudo doesn't pass on a signal sent from this script's own group
  [[ -n $BLACKHOLE ]] && sudo -n pkill -f "kestrel-silent-resolver" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }

# A resolver on 127.0.0.9:53 that takes every query and never answers.
echo 'nameserver 127.0.0.9' > "$WORK/resolv.conf"
sudo -n python3 -c '
# kestrel-silent-resolver
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("127.0.0.9", 53))
t = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
t.bind(("127.0.0.9", 53)); t.listen(64)
import threading
def tcp():
    held = []
    while True:
        c, _ = t.accept(); held.append(c)
threading.Thread(target=tcp, daemon=True).start()
while True:
    s.recvfrom(4096)' &
BLACKHOLE=$!
sleep 1
# prove it: inside the same kind of namespace a lookup must hang (timeout's
# 124), not fail at once (a resolver that isn't there, or nsswitch going
# around /etc/resolv.conf, would make case 3 prove nothing)
EDGE=$(python3 -c 'import json; from urllib.parse import urlsplit; print(next(urlsplit(e["disguise"]).hostname for e in json.load(open("/var/lib/kestrel/exits.json")) if e.get("disguise")))')
sudo -n unshare --mount bash -c "mount --bind '$WORK/resolv.conf' /etc/resolv.conf && timeout 4 getent hosts '$EDGE'" > /dev/null 2>&1
rc=$?
[[ $rc == 124 ]] || { echo "the silent resolver doesn't make lookups hang (getent exit $rc): can't test case 3"; exit 1; }
echo "silent resolver: lookups of $EDGE hang, as inside the Apple tunnel"

# config <city> <case> <port>: the probe device, always disguised
config() {
  python3 - "$STATE/probe.yaml" "$STATE/exits.json" "$1" "$2" "$3" "$WORK/$1-$2-$3.db" <<'PY'
import json, socket, sys, yaml
from urllib.parse import urlsplit
cfg = yaml.safe_load(open(sys.argv[1]))
exits = json.load(open(sys.argv[2]))
city, case, port = sys.argv[3], sys.argv[4], sys.argv[5]
target = dict(next(e for e in exits if e["city"] == city))
others = [dict(e) for e in exits if e["city"] != city]
listed = [target]
if case == "no-disguise":
    target.pop("disguise", None)
elif case == "unresolvable":
    # the edge's real addresses, as the tunnel looks them up before it
    # starts; the name in the URL stays real (it is the TLS name)
    u = urlsplit(target["disguise"])
    target["disguise_addrs"] = sorted({f"{a[4][0]}:{u.port or 443}" for a in socket.getaddrinfo(u.hostname, u.port or 443, socket.AF_INET, socket.SOCK_STREAM)})
elif case == "pinned-no-disguise":
    target.pop("disguise", None)
    if not any(o.get("disguise") for o in others):
        sys.exit("no other exit has a disguised address")
    listed = [target] + others
dev = cfg["kestrel_device"]
dev["exits"] = listed
dev["exit_choice"] = city
dev["stealth"] = True
dev["link"] = "disguised"
cfg["exit_constraint"] = {"direct": f'{target["endpoint"]}/{target["pubkey"]}'}
cfg["socks5_listen"] = f"127.0.0.1:{port}"
cfg["control_listen"] = f"127.0.0.1:{int(port) + 1}"
# its own database: the lookup case runs as root, which has no cache directory here
cfg["cache"] = sys.argv[6]
for k in ("http_proxy_listen", "vpn", "pac_listen"):
    cfg.pop(k, None)
print(yaml.safe_dump(cfg))
PY
}

# run <label> <client> <city> <case> -> "ok <link>" (direct|disguised) or
# "fail"; the client's log is left at $WORK/<label>-<city>-<case>.log
run() {
  local label=$1 client=$2 city=$3 case=$4 port cfg out pid link="" log
  port=$(free_port)
  cfg=$WORK/$city-$case-$port.yaml
  log=$WORK/$label-$city-$case.log
  config "$city" "$case" "$port" > "$cfg" || { echo fail; return; }
  if [[ $case == unresolvable ]]; then
    # every name lookup hangs, for this client only: in its own mount
    # namespace /etc/resolv.conf names the silent resolver
    sudo -n RUST_LOG=geph5_client=debug unshare --mount bash -c "
      mount --bind '$WORK/resolv.conf' /etc/resolv.conf &&
      exec '$client' --config '$cfg'" > "$log" 2>&1 &
  else
    RUST_LOG=geph5_client=debug "$client" --config "$cfg" > "$log" 2>&1 &
  fi
  pid=$!
  PIDS+=("$pid")
  local result=fail
  for _ in $(seq 1 20); do
    out=$(curl -s --max-time 6 --socks5-hostname "127.0.0.1:$port" https://1.1.1.1/cdn-cgi/trace 2>/dev/null) || true
    if grep -q '^ip=' <<<"$out"; then
      link=$(python3 -c '
import json, socket, sys
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=20)
s.sendall((json.dumps({"jsonrpc": "2.0", "method": "kestrel_exit", "params": ["status"], "id": 1}) + "\n").encode())
print(json.loads(s.makefile().readline())["result"].get("link", "?"))' "$((port + 1))" 2>/dev/null)
      result="ok ${link:-?}"
      break
    fi
    sleep 2
  done
  kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
  sudo -n pkill -f -- "--config $cfg" 2>/dev/null
  echo "$result"
}

FAIL=0
# expect <label> <got> <want prefix> [<log> <pattern the log must contain>]
expect() {
  local why=""
  if [[ $2 != $3* ]]; then
    echo "  FAIL $1: got '$2', want '$3'"; FAIL=1; return
  fi
  if [[ -n ${4:-} ]]; then
    # grep reads it all (no -q): under pipefail, -q stopping early makes sed
    # die of SIGPIPE on a long log, which reads as "no match"
    if ! sed -E 's/\x1b\[[0-9;]*m//g' "$4" | grep -E "$5" > /dev/null; then
      echo "  FAIL $1: $2, but the log doesn't say /$5/; its last lines:"
      sed -E 's/\x1b\[[0-9;]*m//g' "$4" | grep -iE "warn|error|fail" | tail -4 | cut -c1-300 | sed 's/^/      /'
      FAIL=1; return
    fi
    why=" (log: /$5/)"
  fi
  echo "  PASS $1: $2$why"
}

CITIES=$(python3 -c 'import json; print(" ".join(e["city"] for e in json.load(open("/var/lib/kestrel/exits.json")) if e.get("disguise")))')
[[ -n $CITIES ]] || { echo "no exit has a disguised address: nothing to test"; exit 1; }
for city in $CITIES; do
  echo "$city:"
  L=$WORK/new-$city
  expect "always disguised, no disguised address known" "$(run new "$CLIENT" "$city" no-disguise)" "ok direct" \
    "$L-no-disguise.log" "no usable disguised address yet: connecting directly"
  expect "always disguised, real disguised address" "$(run new "$CLIENT" "$city" real)" "ok disguised"
  expect "always disguised, every lookup hangs" "$(run new "$CLIENT" "$city" unresolvable)" "ok disguised" \
    "$L-unresolvable.log" "reached the disguised address.*looked up before the tunnel"
  expect "always disguised, pinned here, only the other exit disguised" "$(run new "$CLIENT" "$city" pinned-no-disguise)" "ok direct" \
    "$L-pinned-no-disguise.log" "no usable disguised address yet: connecting directly"
  if [[ -n $CONTROL ]]; then
    C=$WORK/old-$city
    expect "control: old client, no disguised address known" "$(run old "$CONTROL" "$city" no-disguise)" "fail" \
      "$C-no-disguise.log" "has no disguised address"
    expect "control: old client, every lookup hangs" "$(run old "$CONTROL" "$city" unresolvable)" "fail" \
      "$C-unresolvable.log" "did not answer in time"
  fi
done
[[ $FAIL == 0 ]] && echo "always-disguised test: all passed" || { echo "always-disguised test: FAILED"; exit 1; }
