#!/bin/bash
# Kestrel: "Always disguise" never strands a device. Runs a client the way a
# device does (the watch's probe key, a SOCKS port) against each live exit:
#   1. always disguised, but its exit list has no disguised address (a device
#      set up from an old code): it must connect directly, and say so;
#   2. always disguised with the real disguised address: it must connect over it;
#   3. always disguised, the disguised address's name can't be looked up, but
#      the addresses the Apple tunnel looks up beforehand are given: it must
#      still connect over the disguise.
# --control <old client>: case 1 must fail with a client from before the fix.
#
#   always-disguised-test.sh <client> [--control <old client>]
set -uo pipefail
CLIENT=${1:?usage: always-disguised-test.sh <client> [--control <old client>]}
CONTROL=""
[[ ${2:-} == --control ]] && CONTROL=${3:?--control needs a client}
STATE=/var/lib/kestrel
WORK=$(mktemp -d)
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; rm -rf "$WORK"; }
trap cleanup EXIT

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }

# config <city> <case> <port>: the probe device, always disguised, one exit
config() {
  python3 - "$STATE/probe.yaml" "$STATE/exits.json" "$1" "$2" "$3" "$WORK/$1-$2-$3.db" <<'PY'
import json, socket, sys, yaml
from urllib.parse import urlsplit
cfg = yaml.safe_load(open(sys.argv[1]))
exits = json.load(open(sys.argv[2]))
city, case, port = sys.argv[3], sys.argv[4], sys.argv[5]
target = dict(next(e for e in exits if e["city"] == city))
if case == "no-disguise":
    target.pop("disguise", None)
elif case == "unresolvable":
    # the edge's real addresses, as the tunnel looks them up before it starts;
    # the name in the URL stays real (the TLS name), but lookups of it fail:
    # the client is run with a resolver that answers nothing (see below)
    host = urlsplit(target["disguise"]).hostname
    target["disguise_addrs"] = sorted({f"{a[4][0]}:443" for a in socket.getaddrinfo(host, 443, socket.AF_INET, socket.SOCK_STREAM)})
dev = cfg["kestrel_device"]
dev["exits"] = [target]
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

# run <client> <city> <case> -> "ok <link>" (direct|disguised) or "fail"
run() {
  local client=$1 city=$2 case=$3 port cfg out pid link=""
  port=$(free_port)
  cfg=$WORK/$city-$case-$port.yaml
  config "$city" "$case" "$port" > "$cfg" || { echo fail; return; }
  if [[ $case == unresolvable ]]; then
    # every name lookup fails, for this client only: in its own mount
    # namespace /etc/resolv.conf names a resolver nothing answers on (this is
    # what a lookup inside the Apple tunnel amounts to before the link is up)
    echo 'nameserver 127.0.0.9' > "$WORK/resolv.conf"
    sudo -n unshare --mount bash -c "
      mount --bind '$WORK/resolv.conf' /etc/resolv.conf &&
      exec '$client' --config '$cfg'" > "$WORK/$city-$case.log" 2>&1 &
  else
    "$client" --config "$cfg" > "$WORK/$city-$case.log" 2>&1 &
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
  # the namespaced client runs as root under sudo: stop it by its config
  sudo -n pkill -f -- "--config $cfg" 2>/dev/null
  echo "$result"
}

FAIL=0
expect() { # expect <label> <got> <want prefix>
  if [[ $2 == $3* ]]; then echo "  PASS $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; FAIL=1; fi
}

for city in $(python3 -c 'import json; print(" ".join(e["city"] for e in json.load(open("/var/lib/kestrel/exits.json")) if e.get("disguise")))'); do
  echo "$city:"
  expect "always disguised, no disguised address known" "$(run "$CLIENT" "$city" no-disguise)" "ok direct"
  expect "always disguised, real disguised address" "$(run "$CLIENT" "$city" real)" "ok disguised"
  expect "always disguised, name can't be looked up" "$(run "$CLIENT" "$city" unresolvable)" "ok disguised"
  if [[ -n $CONTROL ]]; then
    expect "control: old client, no disguised address known" "$(run "$CONTROL" "$city" no-disguise)" "fail"
    expect "control: old client, name can't be looked up" "$(run "$CONTROL" "$city" unresolvable)" "fail"
  fi
done
[[ $FAIL == 0 ]] && echo "always-disguised test: all passed" || { echo "always-disguised test: FAILED"; exit 1; }
