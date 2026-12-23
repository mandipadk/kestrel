# kestrel-braid

One session carried by many links, any of which can go at any time.

A tunnel is usually as good as the one connection under it: when the network
freezes, resets or throttles that connection, everything inside it breaks.
Here a connection is only a *link*, something to use up and replace. The
session (its streams, what was sent, what arrived) lives above the links and
ends only when one of its ends says so.

```text
   streams     bulk ───┐            ┌──▶ bulk
               page ───┤  session   ├──▶ page
               dns  ───┘            └──▶ dns
                   │                 ▲
        link 1 ────┼── frozen ──✕    │      what it held is sent again
        link 2 ────┴─────────────────┤
        link 3 ──────────────────────┘      made while link 1 still worked
```

## How it works

**Frames can arrive twice.** Every piece of a stream carries its place in it,
windows are totals rather than increments, and so on: a frame received twice,
or late, changes nothing (`frame.rs`). That is why anything on a link that looks
unwell can be sent again on another one at once, without first finding out
whether it arrived.

**A piece picks its link late.** Links are reliable and ordered (TCP, with or
without a WebSocket around it), so what's been handed to one can't be taken back.
Each link is kept about as full as its path holds and no fuller (`pace.rs`),
and whatever is waiting goes to the link that will deliver it first, counting
what that link already holds (`core.rs`). A slow link gets none of a page that a
fast one would finish sooner. Something short never waits behind a download.

**A silent link is suspected, not trusted.** The other end acknowledges what it
takes in. A link with something unacknowledged for a few round trips is
suspected: what it held goes out again elsewhere, and it gets nothing new until
it's heard from.

**Joining takes no round trip.** The first link does the full handshake. The
others open with a ticket (`ticket.rs`), numbered, good once, and keyed by a
secret from that handshake, with data right behind it.

**A link can have a budget.** Either end can be told how many bytes a link may
carry; it's then left before it gets there (`LinkOptions`). Finding that number
out is the job of whoever makes the links: in Kestrel, the client
(`kestrel_links` in `geph5-client`).

`core.rs` holds all of the above and does no I/O: bytes and times go in, bytes
come out. The tests run it over simulated networks in simulated time, among them
ones where links lose, stall and die at random (`tests/simulated.rs`).
`session.rs` puts it on real pipes.

## Older peers

The first bytes of a session tell a peer that knows this from one that speaks
`picomux` (`greeting.rs`), and `Mux` is whichever of the two it turned out to be.
