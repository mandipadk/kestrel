# Kestrel

Kestrel is our private variation of [Geph5](https://github.com/geph-official/geph5):
a self-hosted exit on the Frankfurt server that only the owner's own devices can use.
No Geph broker, no Geph account, no paid plan.

## How it is locked down

- **No broker, ever.** The exit never registers anywhere. An exit with no broker refuses
  to start unless it has a device list (`kestrel_devices`), so it can never become an open
  proxy by misconfiguration.
- **Per-device keys.** Every device has its own ed25519 key. On each connection it signs its
  fresh X25519 hello plus a timestamp; the exit checks the key is enrolled, not revoked,
  and the signature is under 5 minutes old. A captured handshake is useless to replay.
  Anything else gets the connection closed with no reply.
- **Abuse limits.** Mail ports (25, 465, 587, 2525) are blocked in the exit and in the host
  firewall; private, loopback, link-local and cloud metadata addresses are unreachable;
  each device is rate limited (25 MB/s by default); 5 failed handshakes ban an address for
  15 minutes; the host firewall rate-limits new connections per source.
- **Firewall.** Only SSH and TCP 443 are open inbound (`/usr/local/sbin/kestrel-firewall`).

## What Kestrel adds to Geph

- **Shield.** The exit stops ads, trackers and malware for every device (the oisd "big" list,
  ~234k domains, refreshed daily and cached in `/var/lib/kestrel/shield-list.txt`). Blocked
  lookups get NXDOMAIN straight away; blocked connections by name are refused. Counts per device
  per hour, top blocked domains, on/off per device (`kestrelctl shield <dev> on|off`), an allow
  list (`kestrelctl allow <domain>`, `shield-allow.txt`), and a one-hour pause from the apps.
- **Stealth link.** Devices reach the exit over sosistab3 keyed by the exit's public key (which
  only devices hold), so the link is random-looking bytes and the device name never crosses the
  wire in clear. Plain and stealth clients share port 443 (`kestrel/stealth.rs` tells them apart).
  Once every device is on the stealth link, set `kestrel_allow_plain: false` in
  `/etc/kestrel/exit.yaml` and probes get no reply at all (not even Geph's ping echo).
- **Sentinel.** The exit notes each device's network (ASN and country, not the address) and
  whether it came in hidden. If a revoked or replaced key tries again, it records an alert; the
  status page lists it under Needs you.
- **In-tunnel report.** A device can open `status.kestrel.internal` (or `shield-pause`,
  `shield-resume`) through its own tunnel to get its own Shield numbers; the engine exposes it as
  the `kestrel_exit` control method, which the apps use.
- **One session, many links.** A device's session is carried by several connections at once
  (direct ones and disguised ones) and by none in particular: when the network freezes, resets
  or blocks one, what it held is sent again on another and nothing inside the tunnel notices
  (`libraries/kestrel-braid`). The engine watches how its links end. When a few die alike, after
  as many bytes or as many seconds, it takes that for the network's rule, retires each link
  just before it would be cut and has the next one ready; when the rule stops holding, it forgets
  it (`kestrel_links`). Moving to another network keeps the session too. `kestrel_links` on the
  control port shows the links and what was learned; `single_connection: true` for a device, or
  `kestrel_links: false` on an exit, turns it off. Older apps and exits work as before.
- **Lossy networks.** The exit uses BBR towards devices where the kernel has it
  (`deploy/kestrel-sysctl.conf`), so scattered packet loss doesn't throttle a download.
- **The lab.** `kestrel/lab` runs the real engine and exit against hostile networks and
  checks every byte that arrives.
- **Staying connected.** (With an exit or a device that doesn't have the above.) An idle session pings its exit every ~20 s and is dropped after three
  unanswered pings with nothing else heard (anything the exit sends counts, and pings and pongs
  go ahead of queued data, so a busy download never looks dead); the exit pings an idle device
  every minute, and TCP keepalive is on at both ends. A new stream checks the exit is there
  unless it was heard from in the last second; a stream that times out fails alone unless that
  check fails too. An automatic device races its exits every ~10 minutes and after a network
  change, and moves only to a clearly faster one. A known exit (same key) reported at another
  address is dialled there too when its address doesn't answer, and stays there once it does. Revoking a device (or replacing its key) ends its open sessions within
  seconds. A device the exit knows but refuses (revoked key, clock too far off) gets a signed
  answer saying why; the engine keeps it and `conn_info` shows it while connecting
  (`{"state": "Connecting", "reason": "This device's clock is 7 minutes off (fast)",
  "last_refusal": {"reason", "exit", "exit_time", "device_time", "message", "at"}}`).
- **Network-change call.** The apps call the engine's `kestrel_network_changed` control method
  on wake and on a network change, with params `[{"reason": "wake" | "network-change" |
  "retry" | "addresses", "disguise_addrs": {"<city>": ["ip:port", ...]}, "disguise_urls":
  {"<city>": "wss://..."}}]` (all fields optional): it replaces those exits' looked-up disguised
  addresses (refusing ones looked up for a disguised address the exit no longer has), closes
  every session (on a wake, only those that stop answering; for "addresses", none), drops the
  retry backoff, and (except for "addresses") rechecks which exit is fastest a few seconds
  later. On a wake, a session counts as stopped once it has not answered for 12 seconds over
  three pings. The tunnel makes this call at once, without addresses, and looks the disguised
  addresses up alongside (once more after 2 seconds if nothing answers); it hands them over in
  a second call with reason "addresses", on which a session that is cut off tries again right
  away. When that answer names a disguised address on another host than the tunnel looked up
  (or refuses a lookup as stale), the tunnel looks the new host up and sends it in one more
  "addresses" call; it doesn't follow that call's answer up again.
  Answer: `{"closed_sessions": n, "disguise_addrs_set": [city, ...], "errors": [...],
  "disguises": {"<city>": "wss://..."}}`.
- **Apps.** iPhone and Mac (SwiftUI, shared code in `apps/shared`), with Shield, the link
  state, connect-automatically except on trusted Wi-Fi, and setup by `kestrel1:` link or code.
  The iPhone app (packet-tunnel app extension) goes to TestFlight. The Mac app is a menu bar
  app (macOS 14+) whose tunnel is a system extension; it is signed with Developer ID, notarized
  and published as `Kestrel.dmg` on the `mac-latest` release, which the page links.
  `.github/workflows/apple.yml` builds both, tests the engine against the live exit, keeps
  screenshots of every screen, and runs `apps/mac/check-extension.sh` on the built app and on
  the stapled disk image, then installs the app in `/Applications` on the runner and has it ask
  the real `sysextd` for the tunnel (`--check-extension`); anything but "waiting for approval" fails
  the build, so an extension macOS would refuse never gets published.
- **Packet path test.** `kestrel/vpn-path-test.py` drives the engine exactly as the iPhone and Mac
  tunnels do (`send_pkt`/`recv_pkt`, 1450-byte MTU) against a TUN device in a private network
  namespace, loads real pages and a 25 MB download, and fails if any packet to the system is over
  the MTU. `sync.sh` runs it on the live exit after the lockdown test and rolls back if it fails;
  the Apple CI engine tests fetch 20 kB over TCP through the Mac and iPhone engines the same way.
- **Mac updates.** The Mac app updates itself with Sparkle (pinned in `apps/mac/project.yml`).
  CI signs each `.dmg` and the appcast itself with the EdDSA key in the `SPARKLE_ED_KEY` secret
  (backup: `~/.config/kestrel/sparkle` on Chicago); the app trusts only the matching
  `SUPublicEDKey` and requires a signed feed. Each build gets its own `mac-b<N>` release; before
  `mac-latest` (dmg + `appcast.xml`) moves to it, `apps/mac/test-update.sh` updates an older copy
  on the runner with sparkle-cli and checks a tampered feed is refused. `check-update.sh` checks
  the embedded framework, signatures and plist keys. The page's Apps section downloads the
  latest `.dmg` from `/download/mac`, no device needed.

- **Two exits.** Frankfurt and Chicago run the same exit build. `/var/lib/kestrel/exits.json` on
  each lists both; devices learn the list from their report and race both exits, keeping the first
  to finish an authenticated handshake (the one in use gets a 3 s head start), so a dead exit is
  left in 11-14 s. The apps can pin one. Chicago pulls the device list from Frankfurt every minute
  (`pull-devices.sh`) and takes Frankfurt's release daily after it has passed there (`follow.sh`,
  rolled back if its own lockdown test fails; not while `/opt/kestrel/hold` exists there). `live-exits-test.sh` proves automatic choice, pins
  and failover against the live exits; `conn-rate-test.sh` checks that on a good network one
  device opens few connections, far from the firewall's limit per address.
- **Quantum-safe tunnel.** Session keys come from X25519 and ML-KEM-768 together (`kestrel_pq.rs`);
  both hellos are signed so the KEM can't be stripped. Old apps still use the classical handshake
  until `kestrel_require_pq: true`.

- **Disguised link.** For networks that block the exits' addresses or random-looking traffic, each
  exit can have a disguised address: a WebSocket over HTTPS on the owner's Cloudflare zone
  (`kestrel/edge`, run with `launch --public` on each server). Devices carry the same stealth link
  and handshake inside it, so the edge and Cloudflare only see ciphertext and the exit still checks
  the key. The edge answers 404 to anything but its secret path (`~/.config/kestrel/edge-path`),
  connects only to its own exit on 127.0.0.1:443, and limits each visitor by their real address.
  Automatic devices try direct first and add the disguise after 4 s (at once if it worked last);
  "Always disguise" in the apps uses it from the start. The address is in each exit's
  `/var/lib/kestrel/exits.json` (`disguise`), so devices learn it from their report.
  `disguise-test.sh` blackholes the exit's address and proves pages still load; an engine from
  before the disguise fails it (control).
- **Just blocked.** Each exit remembers the last 50 domains Shield blocked per device (in memory).
  The apps list them and allow one for this device or for every device; the page's device sheet
  shows them too. Allow lists merge both ways between the exits (`allow-sync.py`).
- **Exit list without a reconnect, faster failover.** Engines take the exit list from the report at
  once and race to the faster exit; a session whose exit misses a ping for 3 s is dropped, so a
  device leaves a dead exit in seconds.
- **Exit watch.** Every 5 minutes each exit checks the other with a real device handshake and a page
  load, directly and disguised (`watch.sh`, `kestrel-watch.timer`). The page shows 30 days of it;
  ten minutes without an answer, from the exit or from one of its two paths, goes on the page's
  Problems list until it recovers. So does a device list on Chicago older than 10 minutes.
- **Problems list, no pushes.** What the automation finds (`notify.sh`, `problems.py`) is listed
  on the status page with when it started and cleared; nothing goes to a phone or an AI agent.
- **Deploys.** `deploy-release.sh <commit>` puts one commit of branch `kestrel` on the exits as it
  is: build, unit, firewall and lockdown tests, install beside `last-good`, restart, live checks,
  roll back on failure, then Chicago follows. `--dry-run` stops before installing.
- **Drift and expiry checks.** Hourly, `drift.py` compares each exit's release, the live page, the
  disguise edges and Chicago's scripts with the code; a difference older than a day is listed.
  Daily, `expiry.py` reads the TestFlight build and signing certificate dates from GitHub and
  lists each from 14 days before it runs out.
- **Exit priority.** `geph-exit` gets ten times the default CPU weight, 512 MB of protected memory
  and a low OOM score (`deploy/geph-exit-priority.conf`).
- **The old Mac client.** Mac 1.4 finds the round-1 command-line client (its LaunchAgent and the
  proxies it set) and removes it with one click; CI installs a stand-in and checks nothing is left.

## Pieces

| Path | What |
| --- | --- |
| `libraries/geph5-misc-rpc/src/kestrel.rs` | device keys and the signed credential |
| `binaries/geph5-exit/src/kestrel.rs` | the gate, bans, per-device limits and usage |
| `binaries/kestrelctl` | add, list, revoke and rotate devices |
| `kestrel/lockdown-test.sh` | proves only enrolled devices get through |
| `kestrel/deploy-release.sh` | build, test and deploy one commit of `kestrel`, or roll back |
| `kestrel/sync.sh` | rebase on upstream, build, test, deploy or roll back (timer off) |
| `kestrel/security-review.sh` | weekly: audits, firewall, lockdown and a code review |
| `kestrel/deploy/` | systemd units, firewall, config and one-time install |
| `binaries/geph5-exit/src/kestrel/shield.rs` | Shield: lists, NXDOMAIN answers, per-device counts |
| `binaries/geph5-exit/src/kestrel/stealth.rs` | stealth and plain links on one port |
| `apps/ios`, `apps/mac`, `apps/shared` | the iPhone and Mac apps |
| `apps/mac-cli` | the old command-line Mac client (replaced by the app, which removes it) |
| `binaries/geph5-client/src/kestrel_disguise.rs` | the disguised link (WebSocket over HTTPS) |
| `libraries/kestrel-braid` | one session over many links |
| `binaries/geph5-client/src/kestrel_links.rs` | makes the links, and learns what kills them |
| `kestrel/lab` | the hostile networks the engine is measured on |
| `kestrel/edge` | the disguised address's server end |
| `kestrel/watch.sh` | each exit checks the other every 5 minutes |
| `kestrel/drift.py`, `kestrel/expiry.py` | hourly drift check, daily expiry dates |
| `kestrel/notify.sh`, `kestrel/problems.py` | the Problems list on the status page |
| `kestrel/allow-sync.py` | Shield allow lists, merged both ways between the exits |

## On the server

    systemctl status geph-exit                      # the exit (enabled, restarts itself)
    systemctl list-timers 'geph-*'                  # daily sync, weekly review
    /opt/kestrel/current/kestrelctl list            # devices
    /opt/kestrel/current/kestrelctl add ipad --out ipad.yaml
    /opt/kestrel/current/kestrelctl revoke ipad     # its open sessions end within seconds
    kestrel/lockdown-test.sh --live                 # prove the lockdown on the live exit

Releases live in `/opt/kestrel/releases/<commit>`; `current` is what runs and `last-good`
is the last release that passed the live lockdown test. State is in `/var/lib/kestrel`.

## Our changes

Our commits sit on the `kestrel` branch on top of `upstream/master`
(`git log upstream/master..kestrel`). The daily sync rebases them.
