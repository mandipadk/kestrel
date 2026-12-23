#!/usr/bin/env python3
"""Kestrel's hostile network: a device, a network that works against it, an
exit and a website, each in its own network namespace on one Linux machine.

    sudo lab.py --client <geph5-client> --exit <geph5-exit> --ctl <kestrelctl>
                [--scenarios a,b] [--seconds 40] [--runs 1] [--out results.json]
                [--single-connection] [--label new]

Needs Linux, root, nft, tc, conntrack, node and node's `ws`. Everything it
makes (namespaces, a temporary folder) is taken down again at the end.
"""

import argparse
import contextlib
import json
import os
import random
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
EDGE = HERE.parent / "edge" / "server.mjs"
FIREWALL = HERE.parent / "deploy" / "kestrel-firewall"
NS = {n: f"klab-{n}" for n in ("device", "network", "exit", "web")}
DEVICE, DEVICE_NEW = "10.77.0.2", "10.77.0.9"
EXIT, EDGE_IP, WEB = "45.20.0.2", "45.30.0.2", "45.10.0.2"
SOCKS, CONTROL = 19090, 19091
# hostile from the first connection on; the others turn on a device in use
ALWAYS = ("short-lived", "curtain")
EDGE_PATH = "/lab-lab-lab-lab-lab-lab"


def sh(*args, ns=None, check=True, **kw):
    if ns:
        args = ("ip", "netns", "exec", NS[ns], *args)
    return subprocess.run([str(a) for a in args], check=check, text=True, capture_output=True, **kw)


def nft(rules, ns="network"):
    r = sh("nft", "-f", "-", ns=ns, input=rules, check=False)
    if r.returncode:
        raise RuntimeError(f"nft: {r.stderr}\n{rules}")


class Network:
    """The router between the device and everything else."""

    def __init__(self, firewall=FIREWALL, bbr=True):
        self.firewall, self.bbr = firewall, bbr
        self.stop = threading.Event()
        self.threads = []
        self.watch = None

    def up(self):
        self.down()
        for n in NS.values():
            sh("ip", "netns", "add", n)
        for n in NS:
            sh("ip", "link", "set", "lo", "up", ns=n)
        self.wire("device", DEVICE, "network", "10.77.0.1", 24)
        self.wire("exit", EXIT, "network", "45.20.0.1", 24)
        self.wire("exit", WEB.replace(".2", ".3"), "web", WEB, 24)
        sh("ip", "addr", "add", f"{EDGE_IP}/32", "dev", "lo", ns="exit")
        sh("ip", "route", "add", f"{EDGE_IP}/32", "via", EXIT, ns="network")
        sh("ip", "route", "add", "default", "via", "10.77.0.1", ns="device")
        sh("ip", "route", "add", "10.77.0.0/24", "via", "45.20.0.1", ns="exit")
        sh("sysctl", "-qw", "net.ipv4.ip_forward=1", "net.netfilter.nf_conntrack_acct=1", ns="network")
        for n in ("device", "exit"):
            sh("sysctl", "-qw", "net.ipv4.conf.all.route_localnet=1", ns=n)
        # what an exit's setup allows (`deploy/kestrel-sysctl.conf`), or not
        sh("modprobe", "tcp_bbr", check=False)
        allowed = "reno cubic bbr" if self.bbr else "reno cubic"
        sh("sysctl", "-qw", f"net.ipv4.tcp_allowed_congestion_control={allowed}", check=False)
        self.limit_connections()
        # The disguised address: the engine only takes a plain ws:// on its own
        # loopback, so that leads to the edge's address across the network, and
        # from there to the edge beside the exit. One TCP connection throughout.
        nft(f"""
table ip edge {{
  chain out {{
    type nat hook output priority -100;
    ip daddr 127.0.0.1 tcp dport 8790 dnat to {EDGE_IP}:80
  }}
  chain post {{
    type nat hook postrouting priority 100;
    ip daddr {EDGE_IP} masquerade
  }}
}}
""", ns="device")
        nft(f"""
table ip edge {{
  chain pre {{
    type nat hook prerouting priority -100;
    ip daddr {EDGE_IP} tcp dport 80 dnat to 127.0.0.1:8790
  }}
}}
""", ns="exit")
        nft("""
table ip hostile {
  set doomed {
    type inet_service
    flags timeout
  }
  chain rules {
  }
  chain forward {
    type filter hook forward priority 0;
    ct state new counter comment "tracks connections, which nothing else here asks for"
    jump rules
    tcp sport @doomed drop
    tcp dport @doomed drop
  }
}
""")

    def limit_connections(self):
        """The exit's own inbound rules, as its firewall script has them."""
        if not self.firewall:
            return
        rules = Path(self.firewall).read_text().split("rules_in=(", 1)[1].split("\n)", 1)[0]
        sh("iptables", "-N", "KESTREL-IN", ns="exit")
        for line in rules.splitlines():
            line = line.strip()
            if line.startswith('"'):
                sh("iptables", "-A", "KESTREL-IN", *line.strip('"').replace("$PORT", "443").split(), ns="exit")
        sh("iptables", "-I", "INPUT", "-p", "tcp", "--dport", "443", "-m", "conntrack", "--ctstate", "NEW",
           "-j", "KESTREL-IN", ns="exit")

    def wire(self, a, a_ip, b, b_ip, bits):
        sh("ip", "link", "add", f"to-{b}", "netns", NS[a], "type", "veth",
           "peer", "name", f"to-{a}", "netns", NS[b])
        for n, ip, dev in ((a, a_ip, f"to-{b}"), (b, b_ip, f"to-{a}")):
            sh("ip", "addr", "add", f"{ip}/{bits}", "dev", dev, ns=n)
            sh("ip", "link", "set", dev, "up", ns=n)
            # one packet is one packet: loss and limits then mean what they say
            sh("ethtool", "-K", dev, "tso", "off", "gso", "off", "gro", "off", ns=n, check=False)

    def shape(self, rtt_ms, mbit=None, loss=0.0, buffer_ms=100):
        """Half the round trip each way; the bottleneck and its buffer too."""
        for dev in ("to-device", "to-exit"):
            args = ["delay", f"{rtt_ms / 2}ms"]
            packets = 200_000
            if loss:
                args += ["loss", f"{loss}%"]
            if mbit:
                args += ["rate", f"{mbit}mbit"]
                packets = int(mbit * 1e6 / 8 * (buffer_ms + rtt_ms / 2) / 1000 / 1500) + 10
            sh("tc", "qdisc", "replace", "dev", dev, "root", "netem", "limit", packets, *args, ns="network")

    def rule(self, rule):
        nft(f"add rule ip hostile rules {rule}")

    def clear(self):
        nft("flush chain ip hostile rules\nflush set ip hostile doomed")

    def doom(self, after):
        """Freezes every connection `after()` seconds after it starts."""
        self.watch = subprocess.Popen(
            ["ip", "netns", "exec", NS["network"], "stdbuf", "-oL", "conntrack", "-E", "-e", "NEW", "-p", "tcp", "-b", "1048576"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)

        def follow():
            for line in self.watch.stdout:
                port = next((w[6:] for w in line.split() if w.startswith("sport=")), None)
                if port:
                    timer = threading.Timer(after(), self.kill, [port])
                    timer.daemon = True
                    timer.start()

        threading.Thread(target=follow, daemon=True).start()
        time.sleep(0.3)

    def kill(self, port):
        if not self.stop.is_set():
            sh("nft", "add", "element", "ip", "hostile", "doomed", f"{{ {port} timeout 60s }}", ns="network", check=False)

    def every(self, period, action):
        def loop():
            while not self.stop.wait(period):
                action()

        t = threading.Thread(target=loop, daemon=True)
        t.start()
        self.threads.append(t)

    def at(self, seconds, action):
        def wait():
            if not self.stop.wait(seconds):
                action()

        t = threading.Thread(target=wait, daemon=True)
        t.start()
        self.threads.append(t)

    def calm(self):
        self.stop.set()
        for t in self.threads:
            t.join()
        if self.watch:
            self.watch.terminate()
            self.watch.wait()
        self.threads, self.watch, self.stop = [], None, threading.Event()

    def down(self):
        for n in NS.values():
            sh("ip", "netns", "del", n, check=False)


def scenarios(net, lab):
    direct = f"ip saddr {EXIT}"

    def brownout():
        net.rule("drop")
        time.sleep(2)
        net.clear()

    def new_network():
        # another Wi-Fi: the old address is gone, and the system says so
        sh("ip", "addr", "del", f"{DEVICE}/24", "dev", "to-network", ns="device")
        sh("ip", "addr", "add", f"{DEVICE_NEW}/24", "dev", "to-network", ns="device")
        sh("ip", "route", "replace", "default", "via", "10.77.0.1", ns="device")
        # the app waits for the network to settle before it says so
        time.sleep(1.5)
        lab.tell("kestrel_network_changed", [{"reason": "network-change"}])

    def worse_network():
        net.rule("ct reply bytes > 16384 drop")
        new_network()

    return {
        "clean": ("an ordinary good network", dict(rtt_ms=40, mbit=100), lambda: None),
        "lossy": ("far away, and 1% of packets lost each way", dict(rtt_ms=120, mbit=100, loss=1), lambda: None),
        "bufferbloat": ("a slow line with a second of buffer", dict(rtt_ms=40, mbit=20, buffer_ms=1000), lambda: None),
        "brownouts": ("two seconds of nothing, every ten", dict(rtt_ms=50, mbit=100), lambda: net.every(8, brownout)),
        "short-lived": ("every connection is frozen after 6 to 9 seconds", dict(rtt_ms=60, mbit=100),
                        lambda: net.doom(lambda: random.uniform(6, 9))),
        "curtain": ("every connection is frozen after 16 KB from the exit", dict(rtt_ms=60, mbit=100),
                    lambda: net.rule("ct reply bytes > 16384 drop")),
        "blocked": ("after ten seconds the exit's address is blocked", dict(rtt_ms=60, mbit=100),
                    lambda: net.at(10, lambda: net.rule(f"{direct} drop"))),
        "new-network": ("after ten seconds the device is on another network", dict(rtt_ms=60, mbit=100),
                        lambda: net.at(10, new_network)),
        "exit-restarts": ("the exit is restarted, and knows no session any more", dict(rtt_ms=60, mbit=100),
                          lambda: net.at(10, lab.restart_exit)),
        "worse-network": ("the same, and there every connection is frozen after 16 KB", dict(rtt_ms=60, mbit=100),
                          lambda: net.at(10, worse_network)),
    }


class Lab:
    def __init__(self, args, net):
        self.args, self.net = args, net
        self.dir = Path(tempfile.mkdtemp(prefix="klab-"))
        self.procs = []

    def start(self, name, *cmd, ns, env=None):
        log = open(self.dir / f"{name}.log", "w")
        p = subprocess.Popen(["ip", "netns", "exec", NS[ns], *map(str, cmd)], stdout=log, stderr=log,
                             env={**os.environ, **(env or {})}, start_new_session=True)
        self.procs.append(p)
        return p

    def start_exit(self):
        # without root's powers, as its service runs: with them it needs nobody to
        # allow it BBR
        self.exit = self.start("exit", "setpriv", "--bounding-set", "-all,+net_bind_service", "--inh-caps", "-all",
                               self.args.exit, "--config", self.dir / "exit.yaml", ns="exit",
                               env={"RUST_LOG": self.args.log})

    def restart_exit(self):
        os.killpg(self.exit.pid, signal.SIGKILL)
        self.exit.wait()
        self.start_exit()

    def setup(self):
        d = self.dir
        (d / "signing.key").write_bytes(os.urandom(32))
        ctl = [self.args.ctl, "--devices", d / "devices.json", "--signing-secret", d / "signing.key",
               "--endpoint", f"{EXIT}:443", "--exits", d / "none.json"]
        pubkey = sh(*ctl, "pubkey").stdout.strip()
        exits = [{"endpoint": f"{EXIT}:443", "pubkey": pubkey, "city": "Lab", "disguise": f"ws://127.0.0.1:8790{EDGE_PATH}"}]
        (d / "exits.json").write_text(json.dumps(exits))
        ctl[-1] = d / "exits.json"
        sh(*ctl, "add", "lab", "--out", d / "device.yaml")
        (d / "exit.yaml").write_text(f"""signing_secret: {d}/signing.key
c2e_listen: 0.0.0.0:443
b2e_listen: 127.0.0.1:28443
country: DE
city: Lab
kestrel_devices: {d}/devices.json
kestrel_status: {d}/status.json
device_ratelimit: 125000
blocked_ports: [25]
free_ratelimit: 0
kestrel_exits: {d}/exits.json
""")
        (d / "edge").mkdir()
        (d / "edge" / "server.mjs").write_text(Path(self.args.edge).read_text())
        (d / "edge" / "node_modules").symlink_to("/usr/share/nodejs")
        (d / "edge" / "path").write_text(EDGE_PATH)
        self.start("web", sys.executable, HERE / "traffic.py", "serve", WEB, 8080, ns="web")
        self.start_exit()
        self.start("edge", "node", d / "edge" / "server.mjs", ns="exit", env={"KESTREL_EDGE_PATH_FILE": str(d / "edge" / "path")})
        time.sleep(1.5)

    def device(self):
        import yaml

        cfg = yaml.safe_load((self.dir / "device.yaml").read_text())
        for k in ("http_proxy_listen", "control_listen", "pac_listen", "vpn", "control_listen_unix"):
            cfg.pop(k, None)
        cfg["socks5_listen"] = f"127.0.0.1:{SOCKS}"
        cfg["cache"] = str(self.dir / "cache.db")
        cfg["control_listen"] = f"127.0.0.1:{CONTROL}"
        cfg["kestrel_device"].update(stealth=True, **({"single_connection": True} if self.args.single_connection else {}))
        (self.dir / "run.yaml").write_text(yaml.safe_dump(cfg))
        return self.start("device", self.args.client, "--config", self.dir / "run.yaml", ns="device",
                          env={"RUST_LOG": self.args.log})

    def tell(self, method, params):
        """One call to the engine's control port."""
        code = (
            "import socket,sys\ns=socket.create_connection(('127.0.0.1',%d),5)\ns.settimeout(10)\n"
            "s.sendall(sys.argv[1].encode()+b'\\n')\nprint(s.makefile().readline())" % CONTROL)
        call = json.dumps({"jsonrpc": "2.0", "method": method, "params": params, "id": 1})
        r = sh(sys.executable, "-c", code, call, ns="device", check=False)
        try:
            return json.loads(r.stdout).get("result")
        except ValueError:
            return None

    def wait_until_up(self, within=30):
        probe = ("import asyncio,sys\nsys.path.insert(0,%r)\nimport traffic\n"
                 "async def go():\n u=traffic.User(%d,%r,8080,5)\n r,w=await asyncio.wait_for(u.open(b'E',0),4)\n w.write(b'x')\n await asyncio.wait_for(r.readexactly(1),4)\n"
                 "asyncio.run(go())" % (str(HERE), SOCKS, WEB))
        until = time.time() + within
        while time.time() < until:
            if sh(sys.executable, "-c", probe, ns="device", check=False).returncode == 0:
                return
            time.sleep(0.3)
        raise RuntimeError(f"the device never connected; see {self.dir}/device.log")

    def use(self):
        r = sh(sys.executable, HERE / "traffic.py", "use", SOCKS, WEB, 8080, self.args.seconds, ns="device")
        return json.loads(r.stdout)

    def stop(self, p):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(p.pid, signal.SIGKILL)
        p.wait()

    def close(self):
        for p in self.procs:
            self.stop(p)
        if self.args.keep_logs:
            print(f"logs: {self.dir}", file=sys.stderr)
        else:
            shutil.rmtree(self.dir)


def cpu_seconds(p):
    """What a process (under `ip netns exec`, which becomes it) has used."""
    try:
        f = Path(f"/proc/{p.pid}/stat").read_text().rsplit(")", 1)[1].split()
        rss = int(Path(f"/proc/{p.pid}/statm").read_text().split()[1]) * 4096
        return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK"), rss
    except OSError:
        return 0.0, 0


def one_run(args, name):
    net = Network(args.firewall, not args.no_bbr)
    lab = None
    try:
        net.up()
        lab = Lab(args, net)
        about, shape, begin = scenarios(net, lab)[name]
        net.shape(**shape)
        lab.setup()
        if name in ALWAYS:
            begin()
        device = lab.device()
        lab.wait_until_up()
        if name not in ALWAYS:
            begin()
        result = lab.use()
        result["device_cpu_s"], rss = cpu_seconds(device)
        result["device_mb"] = round(rss / 1e6, 1)
        links = lab.tell("kestrel_links", [])
        if links:
            result["links"] = links
        return {"scenario": name, "about": about, **result}
    finally:
        net.calm()
        if lab:
            lab.close()
        net.down()


def main():
    p = argparse.ArgumentParser()
    for name in ("client", "exit", "ctl"):
        p.add_argument(f"--{name}", required=True)
    p.add_argument("--scenarios", default="")
    p.add_argument("--seconds", type=float, default=40)
    p.add_argument("--runs", type=int, default=1)
    p.add_argument("--out")
    p.add_argument("--label", default="")
    p.add_argument("--log", default="error")
    p.add_argument("--keep-logs", action="store_true")
    p.add_argument("--no-bbr", action="store_true", help="an exit whose kernel or setup has no BBR")
    p.add_argument("--firewall", default=str(FIREWALL), help="another kestrel-firewall to take the limits from; '' for none")
    p.add_argument("--edge", default=str(EDGE), help="another edge server.mjs")
    p.add_argument("--single-connection", action="store_true")
    args = p.parse_args()
    if os.geteuid():
        p.error("needs root (it makes network namespaces)")
    names = args.scenarios.split(",") if args.scenarios else list(scenarios(None, None))
    results = []
    for name in names:
        for run in range(args.runs):
            try:
                r = one_run(args, name)
            except Exception as err:
                r = {"scenario": name, "error": str(err)}
            r["label"] = args.label
            results.append(r)
            print(json.dumps({k: v for k, v in r.items() if k not in ("links", "about")}), flush=True)
            if args.out:
                Path(args.out).write_text(json.dumps(results, indent=1))


if __name__ == "__main__":
    main()
