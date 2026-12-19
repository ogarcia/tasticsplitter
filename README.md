<div align="center">

<img src="assets/tasticsplitter-icon.svg" alt="Tastic Splitter" width="128" height="128">

# Tastic Splitter

**[Meshtastic](https://meshtastic.org) client multiplexer with cache**

*One radio, many API clients, all seeing the same node.*

[![Release](https://img.shields.io/github/actions/workflow/status/ogarcia/tasticsplitter/release.yml?branch=master&style=for-the-badge&label=release&logo=githubactions&logoColor=white)](https://github.com/ogarcia/tasticsplitter/actions/workflows/release.yml)
[![Latest version](https://img.shields.io/github/v/release/ogarcia/tasticsplitter?style=for-the-badge&label=version&color=23794a)](https://github.com/ogarcia/tasticsplitter/releases/latest)
[![License: GPL v3](https://img.shields.io/badge/license-GPL--3.0-23794a?style=for-the-badge)](LICENSE)
<br>
[![Rust](https://img.shields.io/badge/Rust-single%20static%20binary-e66100?style=for-the-badge&logo=rust&logoColor=white)](#build)
[![SQLite](https://img.shields.io/badge/SQLite-bundled-003b57?style=for-the-badge&logo=sqlite&logoColor=white)](#how-it-works)
[![Meshtastic client API](https://img.shields.io/badge/Meshtastic-client%20API-67ea94?style=for-the-badge)](https://meshtastic.org/docs/development/device/client-api/)
[![Radio over TCP · serial](https://img.shields.io/badge/radio-TCP%20%C2%B7%20serial-23794a?style=for-the-badge)](#usage)
[![Container image](https://img.shields.io/badge/container-ghcr.io-2496ed?style=for-the-badge&logo=docker&logoColor=white)](https://github.com/ogarcia/tasticsplitter/pkgs/container/tasticsplitter)

[How it works](#how-it-works) · [Usage](#usage) · [Container](#container) · [Test suite](#test-suite)

</div>

---

Tastic Splitter speaks the client API on both sides: it connects to a
physical radio (serial or TCP) and serves a TCP interface to multiple
concurrent clients (the official apps over TCP, the Python CLI, Meshtastic
Web through a bridge, home automation, bots...). The radio's API only takes
one client at a time; the proxy keeps that single session and gives every
client the same view of the radio — it acts as a **faithful mirror**.

Sibling of [Core Splitter](https://github.com/ogarcia/coresplitter), which
does the same for MeshCore.

![The web panel's status view](assets/screenshots/status-dark.png)

<p align="center"><i>The optional <a href="#panel">web panel</a> ·
<a href="assets/screenshots/README.md">more screenshots</a></i></p>

## How it works

```
┌────────┐             ┌────────────────┐                    ┌──────────┐
│ Client │◄───────────►│ Tastic Splitter│◄──────────────────►│ Physical │
│ A      │     TCP     │  (proxy)       │     TCP/serial     │ Radio    │
├────────┤  0x94 0xC3  │                │  ToRadio/FromRadio │ Node     │
│ Client │             │  ┌──────────┐  │                    │          │
│ B      │             │  │  SQLite  │  │                    │          │
└────────┘             │  │ messages │  │                    │          │
                       │  └──────────┘  │                    │          │
                       └────────────────┘                    └──────────┘
```

1. The proxy connects to the radio and sends its own `want_config`. The
   whole answer (my info, node database, channels, config, module
   config, metadata...) is cached in memory, and only then does the TCP
   frontend start listening. If the radio disconnects, every client
   connection is closed and the frontend stops listening until the radio
   is back: the proxy behaves like an absent node rather than serving a
   radio it doesn't have.
2. A client's `want_config` is answered from that cache, in the radio's
   order, ending with the client's own `config_complete_id`. The special
   nonces 69420 (config only) and 69421 (node database only) are
   honoured, splitting the stream exactly as the firmware does. A client gets no other traffic until it completes its
   `want_config`, as with the radio itself.
3. Packets from clients are forwarded to the radio byte for byte (a
   packet without id gets one, since replies are matched by id). The
   radio's `QueueStatus` for it, its routing ACK, any response
   (`request_id`: admin, traceroute, position requests...) and any
   notification about it (`reply_id`) go back only to the client that
   sent it.
4. Packets are paced to the firmware's limits. The firmware takes at
   most a text every 2 s, a traceroute every 30 s and a position,
   waypoint, alert or telemetry packet every 10 s from each API
   connection, and every client shares the proxy's one connection. So
   the proxy holds a packet until the radio will take it; a port that
   must wait doesn't hold up the others. Nothing goes out while the
   radio says its TX queue is full. A packet still waiting after 45 s
   is answered with a `RATE_LIMIT_EXCEEDED` queue status and NAK, as the
   radio would. When the radio refuses a packet for its duty cycle, it
   will refuse everything for minutes, so every waiting packet is
   answered with `DUTY_CYCLE_LIMIT` right away.
5. Once the radio queues a text message from a client, the other clients
   get it as if it had arrived over the air (`from` set to the local
   node), a second later. Refused packets are not echoed, including
   those refused by a NAK in that second: the firmware's own rate limit
   answers with a queue status that says queued.
6. Everything else the radio sends (incoming packets, log records,
   notifications...) goes to every client.
7. The cached node database follows the traffic like the firmware's
   does: last heard, SNR, hops, and the user, position and device
   metrics carried by NODEINFO, POSITION and TELEMETRY packets. New
   nodes are added. The whole configuration is read again after an
   admin command to the local node, when the radio reboots, and every
   `TASTICSPLITTER_RESYNC_MINUTES`.
8. Missed messages: text messages (incoming, or echoed from another
   client) are stored in SQLite. A client is identified by the frontend
   port it connects to — the API carries no app name. When a known
   client completes its `want_config`, the messages it missed are sent
   right after it, except its own. A client never seen before starts
   from that moment. Give each app its own port
   (`--tcp-frontend-port 4403,4404`) so each keeps its own history.
9. Packet history: after every full `want_config` (not 69420 / 69421)
   firmware 2.8 replays the last position, node info, node status and
   telemetry (device, environment... apart) it heard from each node, so
   apps can fill in their node list. The proxy keeps the same history,
   seeded by that replay and kept current by live traffic, and sends it
   to each client after its own `want_config`, oldest first, before its
   missed messages. When the radio replays it again after one of the
   proxy's re-reads, packets the proxy already holds are not sent to the
   clients a second time, and old packets never rewind the cached node
   database. Nodes gone from the radio's node list after a re-read (a
   client removed them, or the firmware purged them) leave the history
   too, so it doesn't bring them back to the apps.
10. Heartbeats and `disconnect` from clients stay in the proxy, which
   keeps the radio session alive with its own heartbeats.

The proxy never re-encodes what it relays, so fields added by firmware
newer than the protobufs it was built with reach the clients intact.

## Requirements

- **Rust edition 2024** (requires Rust ≥ 1.85)
- **Linux** (primary target)

## Build

Each [release](https://github.com/ogarcia/tasticsplitter/releases) has
static binaries for Linux on x86_64 and aarch64, ready to run, with the
web panel and without it (see [Releases](#releases)). To build it
yourself:

```bash
cargo build --release
```

The binary is at `target/release/tasticsplitter`. A build of your own says
`dev` as its version. Add `--features panel` for the web panel (see
[Panel](#panel)); it about doubles the size of the binary (some 12 MB
against 6 MB, static and stripped).

The Meshtastic protobufs are vendored under `protobufs/` (which upstream
revision is in `protobufs/UPSTREAM_REV`) and generated at build time in
pure Rust: no `protoc` is needed. `tools/update-protobufs.sh <revision>`
replaces them with those of another revision.

## Usage

### TCP backend

A node with WiFi/Ethernet, or `meshtasticd`:

```bash
tasticsplitter \
  --tcp-backend-host 192.168.1.100 \
  --tcp-frontend-port 4403 \
  --data-dir /var/lib/tasticsplitter
```

### Serial backend

```bash
tasticsplitter --serial /dev/ttyUSB0 --tcp-frontend-port 4403
```

Clients then connect to the proxy as they would to a network node, e.g.
`meshtastic --host proxy-host`.

### Environment variables

| Variable | Description |
|---|---|
| `TASTICSPLITTER_SERIAL_PORT` | Serial port path |
| `TASTICSPLITTER_BAUD_RATE` | Baud rate (default: 115200) |
| `TASTICSPLITTER_TCP_BACKEND_HOST` | Radio TCP host |
| `TASTICSPLITTER_TCP_BACKEND_PORT` | Radio TCP port (default: 4403) |
| `TASTICSPLITTER_TCP_FRONTEND_HOST` | Frontend TCP bind (default: 0.0.0.0) |
| `TASTICSPLITTER_TCP_FRONTEND_PORT` | Frontend TCP port(s), comma separated (default: 4403) |
| `TASTICSPLITTER_DATA_DIR` | Data directory (default: ./data) |
| `TASTICSPLITTER_LOG_LEVEL` | Log level: off, error, warn, info, debug, verbose |
| `TASTICSPLITTER_LOG_JSON` | Enable JSON event logging |
| `TASTICSPLITTER_RECONNECT_MAX_SECONDS` | Longest wait between radio reconnection attempts (default: 300) |
| `TASTICSPLITTER_RESYNC_MINUTES` | Minutes between full re-reads of the radio's config, 0 = only when it changes (default: 60) |
| `TASTICSPLITTER_MESSAGES_RETENTION_DAYS` | Days to keep stored messages, 0 = forever (default: 0) |
| `TASTICSPLITTER_CLIENTS_RETENTION_DAYS` | Days a client may stay away before it is forgotten, 0 = never (default: 180) |
| `TASTICSPLITTER_STATS_RETENTION_DAYS` | Days to keep the panel's hourly figures, 0 = forever (default: 180; panel builds only) |
| `TASTICSPLITTER_PANEL_LISTEN` | Address of the [panel](#panel) (default: 127.0.0.1:4480; panel builds only) |
| `TASTICSPLITTER_PANEL_TOKEN` | Token the panel asks for; none = open (panel builds only) |
| `TASTICSPLITTER_NO_PANEL` | Don't serve the panel (panel builds only) |

### Sharing the node with direct clients

The node's TCP API serves only one client: a new connection closes the
previous one. If somebody connects to the node directly (e.g. the
official app over WiFi) the proxy loses the radio, closes its clients
and reconnects — which in turn kicks that client out. To leave the node to
whoever is using it, reconnection backs off: 5 s, 10, 20, 40... up to
`TASTICSPLITTER_RECONNECT_MAX_SECONDS`, and only goes back to 5 s after a
session that stayed up for a minute. A node reboot is still recovered in
seconds. There is no way to check whether the node is busy without
taking it over, so the proxy can't simply wait for the direct client to
leave.

### Database maintenance

At startup and every 24 hours the proxy purges the SQLite database
(`<data-dir>/state.db`) according to the retention settings, then returns
the freed space with an incremental vacuum. Messages expire by local
arrival time. A client forgotten after the clients retention is treated
as new when it comes back. In panel builds, the hourly figures behind
its charts go after the stats retention.

### Panel

Built with `--features panel`, the binary also serves a web panel with
what only the splitter knows: the radio as it sees it (connected or
waiting to retry and why, firmware, its TX queue, its channels and how
they are encrypted and bridged to MQTT, the health reports it sends about
itself), the apps on each frontend port (where they connect from, what
they have yet to get), the nodes it caches and the messages it keeps,
read as conversations (to answer, use an app: the panel sends nothing).
Its whole configuration is shown too, every part of it field by field as
the protobufs describe it (secrets, such as channel keys, passwords and
its private key, never: only whether they are set), and any node opens
with everything its node database entry says, its last telemetry of each
kind, who it hears and is heard by, and its last packets.

It also keeps, in memory and only in this build, what went through since
it started: a log of the last 2000 packets, heard or sent, each decoded in
a line (texts, positions, telemetry, traceroutes, ACKs and NAKs...) with
its signal and hops and, for those the apps sent, what became of them;
counters by port, channel, node, hops and hour; the traceroutes and
neighbour reports the radio got; and the splitter's own activity, the
last 1000 things it logged from INFO up (the radio connecting or lost,
apps coming and going, commands from the panel...), whatever
`--log-level` the console has.

Its charts (traffic, battery and channel use) are the exception: they are
kept in the database too, an hour a row, written every few minutes and
as the splitter stops, for as long as `--stats-retention-days` says (180
by default). After a restart they go on from where they were, and a click
on one opens it over longer spans: a day, a week, 30 days, and 3 months, a
year or all of it once that much is kept; what it shows copies as
columns for a spreadsheet, and every hour kept downloads as CSV
(`/api/v1/stats/history.csv`). Hours the splitter was not
running in are left empty, not counted as quiet. A year of them takes
under a megabyte.

It needs no map tiles nor anything else
from the Internet. It is at
`http://127.0.0.1:4480/` unless told otherwise; to reach it from other
machines, or not to serve it at all:

```bash
tasticsplitter --tcp-backend-host 192.168.1.100 --panel-listen 0.0.0.0:4480
tasticsplitter --tcp-backend-host 192.168.1.100 --no-panel
```

`--no-panel` wins over any address or token given. In the full
[container image](#container) the panel listens on every address of the
container (`TASTICSPLITTER_PANEL_LISTEN=0.0.0.0:4480`), so it is reached
only where port 4480 is published; `TASTICSPLITTER_NO_PANEL=true` turns
it off.

From it the radio can also be told to read its configuration again, set
its clock, reboot, forget a node or empty its node database (none of it
goes on the air), and the splitter's database looked after: its size and
what it keeps, a copy to download, its free space given back, old
messages deleted and app identities forgotten. Factory resets are left to
the official apps. Meshtastic has no command to read the radio's clock:
the panel shows it as the receive time it stamps on the packets it hands
over says, with how far it is from the splitter's, or that it has none.

It keeps itself current: `/api/v1/events` streams what changes as it
changes (server-sent events), and the page reads again what it names.
Everything it shows comes from that HTTP API under `/api/v1`, documented
at `/api/docs` ([Scalar](https://scalar.com), served from the binary
itself: it needs no Internet) and described at `/api/openapi.json`.

Without a token the panel and its API are open to whoever reaches them:
leave it on `127.0.0.1`, which is why that is the default, or put a proxy with
its own authentication in front. With `--panel-token` (or
`TASTICSPLITTER_PANEL_TOKEN`) the panel asks for it on a login page, and
the API in the `X-Tasticsplitter-Token` header:

```bash
curl -H 'X-Tasticsplitter-Token: s3cret' http://127.0.0.1:4480/api/v1/radio
```

The reference and its document stay open: they tell how to ask, not what
the splitter knows.

### Running as a systemd service

Install the binary as `/usr/local/bin/tasticsplitter` and create
`/etc/systemd/system/tasticsplitter.service`:

```ini
[Unit]
Description=Meshtastic client multiplexer with cache
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
ExecStart=/usr/local/bin/tasticsplitter
EnvironmentFile=-/etc/tasticsplitter.conf
Environment=TASTICSPLITTER_DATA_DIR=/var/lib/tasticsplitter
DynamicUser=yes
StateDirectory=tasticsplitter
# Serial backend: grant access to the port (dialout on Debian/Ubuntu,
# uucp on Arch)
#SupplementaryGroups=dialout
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The configuration goes in `/etc/tasticsplitter.conf` using the
[environment variables](#environment-variables) above, for example:

```bash
TASTICSPLITTER_SERIAL_PORT=/dev/ttyUSB0
TASTICSPLITTER_TCP_FRONTEND_PORT=4403,4404
TASTICSPLITTER_MESSAGES_RETENTION_DAYS=365
```

Then enable it and follow the log:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now tasticsplitter
journalctl -u tasticsplitter -f
```

The proxy keeps retrying the radio connection on its own and stops
cleanly on `systemctl stop`.

## Test suite

Unit tests: `cargo test`.

Integration tests run the proxy between a fake radio and test clients.
The radio is `fake-meshtastic`, from
[meshctl's fakes](https://meshctl.ogarcia.me/fakes.html): it plays the
firmware's client API, per-connection rate limits, duty cycle, TX queue
and 2.8 history replay included, and the tests check what it received
and when through its events API. Take it from a meshctl release
(`meshctl-fakes-*.tar.gz`) or build it in meshctl's repository with
`cargo build -p meshctl-fakes`, then put it on the `PATH` or point
`FAKE_MESHTASTIC` at it.

The tests need `uv` and use `target/debug/tasticsplitter`, so build it
first:

```bash
cargo build
FAKE_MESHTASTIC=/path/to/fake-meshtastic uv run tools/test_proxy.py
```

Build with `cargo build --features panel` to test the panel too.

Each test gets a fresh fake radio and proxy on ephemeral ports.

| Test | Checks |
|---|---|
| `panel_commands_reach_the_radio_alone` | A node removed and a reboot from the panel reach the radio as admin messages; the node goes from the panel's nodes and no app gets the radio's answers (panel builds only) |
| `panel_sees_what_the_core_sees` | The panel's API shows the radio, its nodes, the apps connected and the messages kept, and its event stream tells of a new message (only built with `--features panel`, skipped otherwise) |
| `config_served_from_cache` | Two clients get the full config with their own nonce; the radio sees a single `want_config` |
| `special_nonces` | 69420 leaves out other nodes; 69421 sends only node infos |
| `incoming_text_fans_out` | A message from the mesh reaches every client |
| `no_traffic_before_handshake` | A client gets nothing until it completes `want_config` |
| `send_routes_replies_and_echoes` | The sender gets its queue status and ACK; the other client gets the echo, not the replies |
| `refused_packet_not_echoed` | A packet the radio refuses is not echoed |
| `packet_without_id_gets_one` | A packet with id 0 is given one before reaching the radio |
| `missed_messages_replayed` | A client that was away gets what it missed, once |
| `own_messages_not_replayed` | A client never gets its own messages back |
| `new_node_reaches_cache` | A node first heard after startup is in the next client's node database |
| `local_admin_triggers_resync` | After `set_owner` the cached config is read again |
| `settings_change_reboot_expected` | The radio rebooting a few seconds after a settings change, as the firmware does, is taken for a reboot (not for another client on the node) and the proxy comes back with the new settings |
| `admin_response_to_requester_only` | An admin response only reaches the client that asked |
| `radio_loss_closes_clients` | Losing the radio closes clients and the frontend; it comes back with the radio |
| `history_after_handshake` | The packet history follows a full `want_config`, oldest first, and not the split ones |
| `history_does_not_rewind_nodes` | Older history packets don't turn back a node's last heard |
| `history_follows_live_traffic` | Newer telemetry replaces the old one in the history; other metrics stay |
| `reconnect_backs_off` | A client that takes the node over is kicked out after 5 s, then 10 s |
| `resync_replay_not_rebroadcast` | The radio's history replay after a re-read doesn't reach connected clients |
| `removed_node_leaves_history` | A node removed from the radio isn't sent in the history any more |
| `texts_paced` | Two clients sending at once both get through, 2 s apart at the radio |
| `rate_limited_text_not_echoed` | A text the radio drops for its rate limit (queued status plus NAK) isn't echoed |
| `duty_cycle_refuses_waiting` | Over the duty cycle, waiting packets get `DUTY_CYCLE_LIMIT` at once; the notification only reaches their sender |
| `full_tx_queue_holds` | Nothing reaches the radio while its TX queue is full, until it frees up |

To try the proxy by hand, run the fake radio on its own (it listens on
4403, as a real one) and put the proxy in front of it; its panel, at
`http://127.0.0.1:4404/`, has its nodes talk:

```bash
fake-meshtastic
```

## Container

The image comes in two flavours:

- **full**, with the [web panel](#panel) listening on port 4480 of the
  container (publish it to reach it, and give it a token if it is reached
  by more than you);
- **slim**, the proxy alone, a binary half the size.

| Tag | Flavour |
| --- | --- |
| `latest`, `master`, `12` | full (`master` is an alias of `latest`, kept for those who follow it) |
| `slim`, `12-slim` | slim |

A multi-stage `Containerfile` is included. Built locally, it compiles the
binary from source; the full flavour is the default, `--target slim`
builds the other:

```bash
docker build -t tasticsplitter -f Containerfile .
docker build --target slim -t tasticsplitter:slim -f Containerfile .
docker run --rm tasticsplitter --help
```

Each release compiles static musl binaries of both flavours for amd64 and
arm64 on native runners (with a cargo cache) and injects them with
`--build-arg BUILDER=prebuilt`, publishing both multi-arch images to
`ghcr.io/ogarcia/tasticsplitter`. Base image versions live in
`versions.env`.

### Serial device in a rootless container

To use a radio on USB from rootless Podman, pass the device in and keep
your supplementary groups. Serial ports are usually `root:uucp` (Arch) or
`root:dialout` (Debian/Ubuntu) with mode `0660`, and rootless Podman drops
your groups inside the container by default, so even if your user is in
that group the proxy gets `failed to open serial port: Permission denied`.
`--group-add keep-groups` (crun runtime) keeps them.

As a Quadlet user unit (`~/.config/containers/systemd/tasticsplitter.container`):

```ini
[Unit]
Description=Meshtastic client multiplexer with cache

[Container]
Image=ghcr.io/ogarcia/tasticsplitter:latest
# The by-id link survives the port coming back as ttyUSB1
AddDevice=/dev/serial/by-id/your-device-id:/dev/ttyUSB0
GroupAdd=keep-groups
Environment=TASTICSPLITTER_SERIAL_PORT=/dev/ttyUSB0
PublishPort=4403:4403
# The panel (full image); leave it out not to reach it from outside
PublishPort=127.0.0.1:4480:4480
Volume=tasticsplitter.volume:/var/lib/tasticsplitter

[Service]
Restart=always

[Install]
WantedBy=default.target
```

With plain `podman run`: `--device /dev/ttyUSB0 --group-add keep-groups`.

`ls -l /dev/serial/by-id/` lists your device ids. If the port still
can't be opened, run the container as root inside (`User=0` and
`Group=0`, or `--user 0:0`); Docker may need it, since it has no
`keep-groups`.

## Releases

Every push to `master` that changes the program is a release: versions are
a plain number that goes up by one each time (`1`, `2`, `3`…), as
systemd's. Once the checks pass, CI tags it, publishes a GitHub release
with static binaries for `x86_64-unknown-linux-musl` and
`aarch64-unknown-linux-musl` (and their `SHA256SUMS`) and the commits
since the last one, and pushes its container images. Binaries and images
come with the web panel (`tasticsplitter-12-<target>.tar.gz`, image
`latest`) and without it (`tasticsplitter-12-slim-<target>.tar.gz`, image
`slim`). `tasticsplitter
--version` says which one a binary is.

Pushes that only touch the docs, the tests or the tools make no release.
One can be made by hand from the Actions tab (*Release*, *Run workflow*).

## Project status

Early. Tested against a Heltec V3 with firmware 2.8.2 over TCP, with the
`meshtastic` CLI (`--info`, `--nodes`, `--traceroute`) alongside other
clients, and comparing the packet history a client gets through the
proxy with the radio's own. Pending: serial backend on real hardware and
the official apps.

Not supported yet:

- **BLE backend**: Meshtastic's BLE API (toRadio / fromRadio / fromNum
  characteristics) differs from the stream API and needs its own
  transport.
- Replay of missed packets other than text messages (waypoints...).
- XModem file transfers with more than one client doing them at once.
