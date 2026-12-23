# The lab

A hostile network on one Linux machine. A device, a network, an exit and a
website each get their own network namespace; the real engine, exit, disguised
address and firewall rules run in them, and the network in between works against
the device.

    sudo python3 lab.py --client <geph5-client> --exit <geph5-exit> --ctl <kestrelctl> \
        --runs 3 --out results.json

Needs root, `nft`, `tc`, `iptables`, `conntrack`, `ethtool`, Python with
`yaml`, and Node with `ws`. It takes down everything it makes.

| network | what it does |
| --- | --- |
| `clean` | 100 Mbit/s, 40 ms |
| `lossy` | 120 ms, 1% of packets lost each way |
| `bufferbloat` | 20 Mbit/s with a second of buffer |
| `brownouts` | nothing gets through for 2 s, every 10 s |
| `short-lived` | every connection is silently frozen 6 to 9 s after it began |
| `curtain` | every connection is silently frozen after 16 KB from the exit |
| `blocked` | the exit's address is blocked 10 s in |
| `new-network` | the device moves to another network 10 s in |
| `exit-restarts` | the exit is restarted 10 s in: connections break, new ones should work at once |
| `worse-network` | the same, and the new one is like `curtain` |

The user on the device does three things at once: a long download, two streams
that echo a byte several times a second, and a new connection for a 200 KB page
every second. Each byte that arrives is checked.

What comes out, per run: the download's speed and longest pause, connections
broken, how long an echo takes while the download runs, pages loaded and failed
with their time, the links the session used, the engine's CPU time and memory,
and `wrong_bytes`, which must be 0.

To compare two builds, run it once with each. `--no-bbr`, `--firewall` and
`--edge` give an exit another setup, `--single-connection` turns the many links
off.
