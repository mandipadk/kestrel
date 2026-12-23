#!/usr/bin/env bash
# Kestrel wake test: connections opened right after a wake succeed, even when
# every session died during the sleep.
#
#   wake-test.sh <bin-dir> [--expect-fail]
#
# Starts a throwaway exit from <bin-dir> on localhost (its own key and device
# list, as lockdown-test.sh does) and a device reaching it through a small
# relay. The relay can cut every connection through it without a word:
# nothing more is forwarded and nothing is closed, as when a sleep loses a
# session (the network's or the exit's state for it is gone). Connections
# made after the cut get through as usual. It can also hold everything for
# $HOLD seconds (5 by default) and then deliver it, as a slow network does
# for a while after a wake. The device is told "wake" through
# its control method, as the apps do, right after the cut, while the last
# packet it heard is moments old.
#   1. a wake while every session still answers: connections opened at once
#      all succeed, and no session is closed;
#   2. a wake on a link that holds everything for $HOLD seconds: connections
#      opened at once all succeed, and no session is closed;
#   3. every session cut, then a wake: connections opened at once all succeed
#      (on a new session, or the same one over new links), none fails.
# --expect-fail: a control run with an engine from before the fix, which must
# fail check 3. --expect-fail-slow: a control run with an engine whose wake
# probe gives up too soon, which must close sessions in check 2.
# Exits non-zero if any check fails.
set -uo pipefail

BIN=${1:?usage: wake-test.sh <bin-dir> [--expect-fail|--expect-fail-slow]}
CONTROL=${2:-}
CLIENT=$BIN/geph5-client
CTL=$BIN/kestrelctl
CONNS=${CONNS:-6}
HOLD=${HOLD:-5}
WAKE_PROBE_WITHIN=12  # session.rs

PASS=0
FAIL=0
ok()   { echo "  ok    $*"; PASS=$((PASS + 1)); }
bad()  { echo "  FAIL  $*"; FAIL=$((FAIL + 1)); }

WORK=$(mktemp -d /tmp/kestrel-wake.XXXXXX)
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done
  pkill -f "$WORK/" 2>/dev/null
  wait 2>/dev/null
  [[ -n ${KEEP:-} || $FAIL != 0 ]] && echo "kept $WORK" || rm -rf "$WORK"
}
trap cleanup EXIT

free_port() { python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])'; }
through() { curl -sS --max-time "${3:-25}" --socks5-hostname "127.0.0.1:$1" "$2"; }
rpc() { python3 - "$CTLPORT" "$1" "${2:-[]}" <<'PY'
import json, socket, sys
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=20)
s.sendall((json.dumps({"jsonrpc": "2.0", "method": sys.argv[2], "params": json.loads(sys.argv[3]), "id": 1}) + "\n").encode())
print(s.makefile().readline().strip())
PY
}
connected() { grep -c "session connected" "$WORK/client.log"; }
# connections made for sessions that outlive theirs (0 with an engine without them)
links_made() { rpc kestrel_links | python3 -c 'import json, sys; print(sum(s["links_made"] for s in json.load(sys.stdin).get("result") or []))'; }
died() { grep -c "MUX-DIED" "$WORK/client.log"; }

# opens $CONNS connections at once; prints how many loaded the page
burst() {
  local i n=0
  for i in $(seq "$CONNS"); do
    ( out=$(through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 45 2>"$WORK/burst-$1-$i.err") \
        && grep -q '^ip=' <<<"$out" && touch "$WORK/burst-$1-$i.ok" ) &
  done
  wait  # (inside $(...): only these)
  for i in $(seq "$CONNS"); do [[ -e $WORK/burst-$1-$i.ok ]] && n=$((n + 1)); done
  echo "$n"
}

export KESTREL_EXITS=$WORK/exits.json
SECRET=$WORK/signing.key
DEVICES=$WORK/devices.json
PORT=$(free_port); RELAY=$(free_port); SOCKS=$(free_port); CTLPORT=$(free_port)
head -c 32 /dev/urandom > "$SECRET"
echo '{"devices":[]}' > "$DEVICES"
PUBKEY=$("$CTL" --signing-secret "$SECRET" pubkey)
echo "[{\"city\": \"Frankfurt\", \"endpoint\": \"127.0.0.1:$RELAY\", \"pubkey\": \"$PUBKEY\"}]" > "$KESTREL_EXITS"
echo "Kestrel wake test ($BIN; throwaway exit on 127.0.0.1:$PORT behind a relay on $RELAY)"

cat > "$WORK/exit.yaml" <<EOF
signing_secret: $SECRET
c2e_listen: 127.0.0.1:$PORT
b2e_listen: 127.0.0.1:$(free_port)
country: DE
city: Frankfurt
kestrel_devices: $DEVICES
kestrel_status: $WORK/status.json
EOF
"$BIN/geph5-exit" --config "$WORK/exit.yaml" > "$WORK/exit.log" 2>&1 &
PIDS+=($!)

# the relay: SIGUSR1 cuts every connection through it so far, silently;
# SIGUSR2 holds everything for $HOLD seconds, then delivers it
python3 - "$RELAY" "127.0.0.1:$PORT" "$HOLD" > "$WORK/relay.log" 2>&1 <<'PY' &
import signal, socket, sys, threading, time
lp = int(sys.argv[1]); host, port = sys.argv[2].rsplit(":", 1)
hold_for = float(sys.argv[3])
lock = threading.Lock()
live = []
held_until = [0.0]
class Link:
    cut = False
def pump(a, b, link):
    try:
        while (d := a.recv(65536)):
            wait = held_until[0] - time.monotonic()
            if wait > 0:
                time.sleep(wait)
            if not link.cut:
                b.sendall(d)
    except OSError:
        pass
    if not link.cut:
        for s in (a, b):
            try: s.shutdown(socket.SHUT_RDWR)
            except OSError: pass
def cut(*_):
    with lock:
        for link in live:
            link.cut = True
        print(f"cut {len(live)} connections", flush=True)
        live.clear()
def hold(*_):
    held_until[0] = time.monotonic() + hold_for
    print(f"holding everything for {hold_for:g}s", flush=True)
signal.signal(signal.SIGUSR1, cut)
signal.signal(signal.SIGUSR2, hold)
srv = socket.socket(); srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", lp)); srv.listen(64)
while True:
    c, _ = srv.accept()
    u = socket.create_connection((host, int(port)))
    link = Link()
    with lock:
        live.append(link)
    for a, b in ((c, u), (u, c)):
        threading.Thread(target=pump, args=(a, b, link), daemon=True).start()
PY
RELAY_PID=$!
PIDS+=($RELAY_PID)
sleep 2
kill -0 "${PIDS[0]}" 2>/dev/null || { bad "throwaway exit did not start: $(tail -1 "$WORK/exit.log")"; exit 1; }

"$CTL" --devices "$DEVICES" --signing-secret "$SECRET" --endpoint "127.0.0.1:$RELAY" add wake-probe --out "$WORK/probe.yaml" >/dev/null
python3 - "$WORK/probe.yaml" "$SOCKS" "$CTLPORT" > "$WORK/client.yaml" <<'PY'
import sys, yaml
cfg = yaml.safe_load(open(sys.argv[1]))
cfg["socks5_listen"] = f"127.0.0.1:{sys.argv[2]}"
cfg["control_listen"] = f"127.0.0.1:{sys.argv[3]}"
cfg["http_proxy_listen"] = None
cfg["pac_listen"] = None
cfg["allow_lan"] = False
cfg["kestrel_device"]["link"] = "direct"
print(yaml.safe_dump(cfg))
PY
RUST_LOG=geph5_client=info,picomux=warn "$CLIENT" --config "$WORK/client.yaml" > "$WORK/client.log" 2>&1 &
PIDS+=($!)

up=""
for _ in $(seq 30); do through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 10 >/dev/null 2>&1 && { up=1; break; }; sleep 1; done
[[ -n $up ]] && ok "the device connects through the relay" || { bad "the device does not connect"; exit 1; }
# a little traffic for a while, so the pool has its sessions
for _ in $(seq 10); do through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 10 >/dev/null 2>&1; sleep 1; done
echo "  ..    $(connected) sessions connected so far"

# 1. a wake while every session answers
before_died=$(died)
through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 10 >/dev/null 2>&1
reply=$(rpc kestrel_network_changed '[{"reason": "wake"}]')
n=$(burst live)
[[ $n == "$CONNS" ]] && ok "wake, sessions answering: $n/$CONNS connections opened at once succeed" \
  || bad "wake, sessions answering: only $n/$CONNS connections succeed (reply: $reply)"
sleep 5
[[ $(died) == "$before_died" ]] && ok "no session was closed" || bad "$(( $(died) - before_died )) sessions closed after a wake while they answered"

# 2. a wake, and the link holds everything for $HOLD seconds, as a slow
# network does just after a wake: the sessions are slow, not gone
before_died=$(died)
before_conn=$(connected)
through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 10 >/dev/null 2>&1
kill -USR2 "$RELAY_PID"
reply=$(rpc kestrel_network_changed '[{"reason": "wake"}]')
start=$(date +%s.%N)
n=$(burst slow)
took=$(python3 -c "print(round($(date +%s.%N) - $start, 1))")
echo "  ..    relay: $(tail -1 "$WORK/relay.log"); engine: $reply"
# the wake probe has until WAKE_PROBE_WITHIN to hear back; wait it out
sleep $(( WAKE_PROBE_WITHIN + 3 ))
closed=$(( $(died) - before_died ))
if [[ $CONTROL == --expect-fail-slow ]]; then
  (( closed > 0 )) && ok "control: an engine whose wake probe gives up too soon closed $closed sessions on a link slow for ${HOLD}s" \
    || bad "control: an engine whose wake probe gives up too soon kept every session"
else
  [[ $n == "$CONNS" ]] && ok "wake, link slow for ${HOLD}s: $n/$CONNS connections opened at once succeed (all done in ${took}s)" \
    || bad "wake, link slow for ${HOLD}s: only $n/$CONNS connections succeed ($(cat "$WORK"/burst-slow-*.err 2>/dev/null | sort | uniq -c | head -3 | tr '\n' ' '))"
  (( closed == 0 )) && ok "no session was closed ($(( $(connected) - before_conn )) new dialled)" \
    || bad "$closed sessions closed after a wake on a link slow for ${HOLD}s"
fi

# 3. every session cut during the "sleep", then a wake at once, while the
# last packet heard is moments old
before_conn=$(connected)
before_links=$(links_made)
through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 10 >/dev/null 2>&1
kill -USR1 "$RELAY_PID"
reply=$(rpc kestrel_network_changed '[{"reason": "wake"}]')
start=$(date +%s.%N)
n=$(burst cut)
took=$(python3 -c "print(round($(date +%s.%N) - $start, 1))")
echo "  ..    relay: $(tail -1 "$WORK/relay.log"); engine: $reply"
if [[ $CONTROL == --expect-fail ]]; then
  [[ $n != "$CONNS" ]] && ok "control: an engine from before the fix failed $(( CONNS - n ))/$CONNS connections after the wake" \
    || bad "control: an engine from before the fix got all $CONNS connections through"
else
  [[ $n == "$CONNS" ]] && ok "every session cut, then a wake: $n/$CONNS connections opened at once succeed (all done in ${took}s)" \
    || bad "every session cut, then a wake: only $n/$CONNS connections succeed ($(cat "$WORK"/burst-cut-*.err 2>/dev/null | sort | uniq -c | head -3 | tr '\n' ' '))"
  (( $(connected) > before_conn )) && ok "they went over a new session ($(( $(connected) - before_conn )) dialled)" \
    || { (( $(links_made) > before_links )) && ok "the session lived on, over $(( $(links_made) - before_links )) new links"; } \
    || bad "neither a new session nor a new link after the cut"
fi
through "$SOCKS" https://1.1.1.1/cdn-cgi/trace 15 >/dev/null 2>&1 && ok "pages still load afterwards" || bad "pages don't load afterwards"

echo "wake: $PASS passed, $FAIL failed"
[[ $FAIL == 0 ]]
