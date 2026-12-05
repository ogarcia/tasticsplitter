#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["meshtastic"]
# ///
"""Integration tests: tasticsplitter between meshctl's fake Meshtastic radio
and test clients.

Builds nothing: run `cargo build` first, it uses target/debug/tasticsplitter.
Built with `--features panel`, the panel is tested too; skipped otherwise.
The radio is `fake-meshtastic` from meshctl's fakes: `$FAKE_MESHTASTIC`, or
the one on the PATH.
"""
import asyncio
import json
import logging
import os
import pathlib
import random
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import base64
import urllib.error
import urllib.parse
import urllib.request

from meshtastic.protobuf import admin_pb2, mesh_pb2, portnums_pb2, telemetry_pb2

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
log = logging.getLogger("test")

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINARY = os.path.join(ROOT, "target", "debug", "tasticsplitter")
FAKE = os.environ.get("FAKE_MESHTASTIC") or shutil.which("fake-meshtastic")
TIMEOUT = 5.0
# Set by main(): whether the binary was built with the panel.
PANEL = False


class Skip(Exception):
    """A test that cannot run with this build."""


def has_panel() -> bool:
    """Whether the binary was built with the panel."""
    help_text = subprocess.run([BINARY, "--help"], capture_output=True, text=True).stdout
    return "--panel-listen" in help_text

START1, START2 = 0x94, 0xC3
BROADCAST = 0xFFFFFFFF
# The fake radio's own node.
MY_NODE = 0x1234ABCD
ALICE, BOB = 0x22222222, 0x33333333

# The radio as each test starts it: one client at a time, firmware 2.8 (its
# slim node list and replay after want_config), and two nodes with what they
# last told, replayed in the firmware's order: positions, device telemetry,
# environment telemetry.
NODE_FILE = f"""
owner = "Fake Radio"
owner_short = "FAKE"

[fake]
# The fake numbers its radio after one of its ships unless told.
id = "!{MY_NODE:08x}"
one_client = true
firmware = "2.8.0.fake"

[[fake.node]]
id = "!{ALICE:08x}"
long_name = "Alice"
short_name = "ALI"
hops_away = 1
lat = 43.3311401
lon = -8.4637327
heard = "10m"

[[fake.node]]
id = "!{BOB:08x}"
long_name = "Bob"
short_name = "BOB"
hops_away = 0
heard = "1h"
battery = 80
temperature = 21.5
"""


def frame(payload: bytes) -> bytes:
    return bytes([START1, START2]) + struct.pack(">H", len(payload)) + payload


class FrameReader:
    def __init__(self, reader: asyncio.StreamReader):
        self.r = reader

    async def read(self) -> bytes:
        while True:
            b = await self.r.readexactly(1)
            if b[0] != START1:
                continue
            if (await self.r.readexactly(1))[0] != START2:
                continue
            (length,) = struct.unpack(">H", await self.r.readexactly(2))
            return await self.r.readexactly(length)


class FakeRadio:
    """meshctl's fake-meshtastic, driven through its API and checked
    through its events."""

    def __init__(self):
        self.dir = pathlib.Path(tempfile.mkdtemp(prefix="tasticsplitter-radio-"))
        (self.dir / "node.toml").write_text(NODE_FILE)
        self.port = 0
        self.api = None
        self.proc = None

    async def start(self):
        ready = self.dir / "ready.json"
        ready.unlink(missing_ok=True)
        self.proc = subprocess.Popen(
            [FAKE, "--config", str(self.dir / "node.toml"), "--ready-file", str(ready), str(self.port)],
            stdout=open(self.dir / "radio.log", "a"),
            stderr=subprocess.STDOUT,
        )
        for _ in range(200):
            if ready.exists():
                break
            await asyncio.sleep(0.05)
        else:
            raise TimeoutError("fake radio not ready")
        ports = json.loads(ready.read_text())
        self.port, self.api = ports["port"], ports["api"]

    async def stop(self):
        """Go away like a powered-off node."""
        if self.proc:
            self.proc.terminate()
            self.proc.wait(timeout=5)
            self.proc = None

    def cleanup(self, keep: bool):
        if keep:
            log.error("radio log: %s", self.dir / "radio.log")
        else:
            shutil.rmtree(self.dir, ignore_errors=True)

    def command(self, line: str) -> str:
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.api}/command",
            json.dumps({"line": line}).encode(),
            {"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=5) as answer:
            said = json.load(answer)
        log.info("  radio: %s -> %s", line, said)
        return said

    def events(self, kind: str) -> list[dict]:
        """What the radio said so far, of these kinds (comma separated)."""
        query = urllib.parse.urlencode({"kind": kind})
        with urllib.request.urlopen(f"http://127.0.0.1:{self.api}/events?{query}", timeout=5) as answer:
            return json.load(answer)

    # What tests ask of it.

    @property
    def want_configs(self) -> list[int]:
        return [e["nonce"] for e in self.events("config_asked")]

    @property
    def connect_times(self) -> list[float]:
        return [e["t_ms"] / 1000 for e in self.events("connected")]

    def received_packets(self) -> list[dict]:
        """Every packet a client sent, as protobuf JSON."""
        return [e["message"]["packet"] for e in self.events("received") if "packet" in e["message"]]

    def accepted(self) -> list[tuple[float, dict]]:
        """(seconds, packet) for each packet the radio took."""
        received = {e["n"]: e for e in self.events("received")}
        return [
            (e["t_ms"] / 1000, received[e["of"]]["message"]["packet"])
            for e in self.events("accepted")
        ]

    # What happens to it.

    def inject_text(self, text: str, src=ALICE, channel=0):
        self.command(f"say #{channel} as !{src:08x} {text}")

    def inject_telemetry(self, num: int, battery_level: int):
        self.command(f"telemetry !{num:08x} battery={battery_level}")

    def inject_nodeinfo(self, num: int, long_name: str):
        self.command(f"node add id=!{num:08x} long_name={long_name} short_name={long_name[:4]}")


def portnum(p: dict) -> str:
    return p.get("decoded", {}).get("portnum", "")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Client:
    def __init__(self, reader, writer):
        self.frames = FrameReader(reader)
        self.w = writer

    @classmethod
    async def connect(cls, port: int) -> "Client":
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        return cls(reader, writer)

    def send(self, msg: mesh_pb2.ToRadio):
        self.w.write(frame(msg.SerializeToString()))

    async def recv(self, timeout=TIMEOUT) -> mesh_pb2.FromRadio:
        msg = mesh_pb2.FromRadio()
        msg.ParseFromString(await asyncio.wait_for(self.frames.read(), timeout))
        return msg

    async def handshake(self, nonce=None) -> list[mesh_pb2.FromRadio]:
        """want_config and everything up to its config_complete_id."""
        nonce = nonce or random.randint(1, 60000)
        self.send(mesh_pb2.ToRadio(want_config_id=nonce))
        got = []
        while True:
            msg = await self.recv()
            got.append(msg)
            if msg.WhichOneof("payload_variant") == "config_complete_id":
                assert msg.config_complete_id == nonce, (msg.config_complete_id, nonce)
                return got

    async def expect(self, predicate, timeout=TIMEOUT) -> mesh_pb2.FromRadio:
        """First message matching predicate; the rest are skipped."""
        deadline = asyncio.get_running_loop().time() + timeout
        while True:
            left = deadline - asyncio.get_running_loop().time()
            if left <= 0:
                raise TimeoutError("expected message never arrived")
            msg = await self.recv(left)
            if predicate(msg):
                return msg

    async def nothing(self, predicate=lambda m: True, wait=1.0):
        """Assert no matching message arrives within `wait` seconds."""
        try:
            msg = await self.expect(predicate, wait)
        except (TimeoutError, asyncio.TimeoutError):
            return
        raise AssertionError(f"unexpected message: {msg}")

    def send_text(self, text: str, packet_id: int, channel=0, to=BROADCAST):
        self.send(
            mesh_pb2.ToRadio(
                packet=mesh_pb2.MeshPacket(
                    to=to,
                    id=packet_id,
                    channel=channel,
                    want_ack=True,
                    decoded=mesh_pb2.Data(
                        portnum=portnums_pb2.TEXT_MESSAGE_APP, payload=text.encode()
                    ),
                )
            )
        )

    def close(self):
        self.w.close()


def is_text(text: str):
    def check(m):
        return (
            m.WhichOneof("payload_variant") == "packet"
            and m.packet.decoded.portnum == portnums_pb2.TEXT_MESSAGE_APP
            and m.packet.decoded.payload == text.encode()
        )

    return check


def is_queue_status(packet_id: int):
    return lambda m: (
        m.WhichOneof("payload_variant") == "queueStatus"
        and m.queueStatus.mesh_packet_id == packet_id
    )


def is_response_to(packet_id: int):
    return lambda m: (
        m.WhichOneof("payload_variant") == "packet"
        and m.packet.decoded.request_id == packet_id
    )


def is_nak(packet_id: int, error: int):
    def check(m):
        if not is_response_to(packet_id)(m):
            return False
        if m.packet.decoded.portnum != portnums_pb2.ROUTING_APP:
            return False
        routing = mesh_pb2.Routing()
        routing.ParseFromString(m.packet.decoded.payload)
        return routing.error_reason == error

    return check


def is_notification(m) -> bool:
    return m.WhichOneof("payload_variant") == "clientNotification"


async def collect(c: "Client", wait=1.0) -> list[mesh_pb2.FromRadio]:
    """Everything the client gets within `wait` seconds."""
    got = []
    deadline = asyncio.get_running_loop().time() + wait
    try:
        while (left := deadline - asyncio.get_running_loop().time()) > 0:
            got.append(await c.recv(left))
    except (TimeoutError, asyncio.TimeoutError):
        pass
    return got


def get_owner(packet_id: int) -> mesh_pb2.ToRadio:
    req = admin_pb2.AdminMessage(get_owner_request=True)
    return mesh_pb2.ToRadio(
        packet=mesh_pb2.MeshPacket(
            to=MY_NODE,
            id=packet_id,
            decoded=mesh_pb2.Data(
                portnum=portnums_pb2.ADMIN_APP,
                payload=req.SerializeToString(),
                want_response=True,
            ),
        )
    )


RATE_LIMIT_EXCEEDED = mesh_pb2.Routing.Error.RATE_LIMIT_EXCEEDED
DUTY_CYCLE_LIMIT = mesh_pb2.Routing.Error.DUTY_CYCLE_LIMIT


def is_history(m) -> bool:
    return m.WhichOneof("payload_variant") == "packet" and m.packet.decoded.portnum in (
        portnums_pb2.POSITION_APP,
        portnums_pb2.TELEMETRY_APP,
    )


def describe(m) -> str:
    """'position:<node>' or 'telemetry:<kind>:<node>[:<battery>]' for a packet."""
    p = m.packet
    sender = f"{getattr(p, 'from'):08x}"
    if p.decoded.portnum == portnums_pb2.POSITION_APP:
        return f"position:{sender}"
    t = telemetry_pb2.Telemetry()
    t.ParseFromString(p.decoded.payload)
    kind = t.WhichOneof("variant")
    extra = f":{t.device_metrics.battery_level}" if kind == "device_metrics" else ""
    return f"telemetry:{kind}:{sender}{extra}"


async def history_after_handshake(c: Client, nonce=None) -> list[str]:
    """Handshake, then the packets that follow it right away."""
    await c.handshake(nonce)
    got = []
    try:
        while True:
            m = await c.recv(0.5)
            if is_history(m):
                got.append(describe(m))
    except (TimeoutError, asyncio.TimeoutError):
        return got


def node_names(stream) -> dict[int, str]:
    return {
        m.node_info.num: m.node_info.user.long_name
        for m in stream
        if m.WhichOneof("payload_variant") == "node_info"
    }


class Env:
    """A fake radio plus a proxy with two frontend ports."""

    async def __aenter__(self):
        self.radio = FakeRadio()
        await self.radio.start()
        self.ports = [free_port(), free_port()]
        self.data_dir = tempfile.mkdtemp(prefix="tasticsplitter-test-")
        self.panel_port = free_port() if PANEL else None
        panel_args = ["--panel-listen", f"127.0.0.1:{self.panel_port}"] if PANEL else []
        self.proc = subprocess.Popen(
            [
                BINARY,
                "--tcp-backend-host", "127.0.0.1",
                "--tcp-backend-port", str(self.radio.port),
                "--tcp-frontend-host", "127.0.0.1",
                "--tcp-frontend-port", ",".join(map(str, self.ports)),
                "--data-dir", self.data_dir,
                "--log-level", "debug",
                *panel_args,
            ],
            # What it logs goes to stdout; both are kept for the tests that read it.
            stdout=open(os.path.join(self.data_dir, "proxy.log"), "w"),
            stderr=subprocess.STDOUT,
        )
        await self.wait_listening(self.ports[0])
        return self

    async def __aexit__(self, *exc):
        self.proc.terminate()
        self.proc.wait(timeout=5)
        await self.radio.stop()
        failed = exc[0] is not None and not issubclass(exc[0], Skip)
        self.radio.cleanup(keep=failed)
        if failed:
            log.error("proxy log: %s", os.path.join(self.data_dir, "proxy.log"))
        else:
            shutil.rmtree(self.data_dir, ignore_errors=True)

    async def wait_listening(self, port, timeout=10.0):
        deadline = asyncio.get_running_loop().time() + timeout
        while asyncio.get_running_loop().time() < deadline:
            try:
                _, w = await asyncio.open_connection("127.0.0.1", port)
                w.close()
                return
            except OSError:
                await asyncio.sleep(0.1)
        raise TimeoutError(f"proxy not listening on {port}")

    async def api(self, path: str):
        """GET a path of the panel's API, as JSON."""
        if self.panel_port is None:
            raise Skip("built without the panel")
        url = f"http://127.0.0.1:{self.panel_port}/api/v1{path}"

        def get():
            with urllib.request.urlopen(url, timeout=TIMEOUT) as response:
                return json.load(response)

        return await asyncio.to_thread(get)

    async def api_do(self, method: str, path: str) -> int:
        """Ask the panel's API to do something; its status code."""
        if self.panel_port is None:
            raise Skip("built without the panel")
        url = f"http://127.0.0.1:{self.panel_port}/api/v1{path}"

        def do():
            try:
                with urllib.request.urlopen(urllib.request.Request(url, method=method), timeout=TIMEOUT) as r:
                    return r.status
            except urllib.error.HTTPError as e:
                return e.code

        return await asyncio.to_thread(do)

    def events(self) -> "asyncio.Queue[str]":
        """The panel's event stream, as the names of its events."""
        if self.panel_port is None:
            raise Skip("built without the panel")
        url = f"http://127.0.0.1:{self.panel_port}/api/v1/events"
        loop = asyncio.get_running_loop()
        names: asyncio.Queue[str] = asyncio.Queue()

        def read():
            with urllib.request.urlopen(url, timeout=30) as response:
                for line in response:
                    if line.startswith(b"event: "):
                        name = line[7:].strip().decode()
                        loop.call_soon_threadsafe(names.put_nowait, name)

        threading.Thread(target=read, daemon=True).start()
        return names

    async def client(self, which=0, handshake=True) -> Client:
        c = await Client.connect(self.ports[which])
        if handshake:
            await c.handshake()
        return c


# --- Tests ---

async def test_panel_sees_what_the_core_sees(env: Env):
    a = await env.client()
    radio = await env.api("/radio")
    assert radio["state"] == "up", radio
    assert radio["node"]["id"] == f"!{MY_NODE:08x}", radio
    assert radio["node"]["long_name"] == "Fake Radio", radio
    assert radio["node"]["firmware"] == "2.8.0.fake", radio

    nodes = {n["num"]: n for n in await env.api("/nodes")}
    assert set(nodes) == {MY_NODE, ALICE, BOB}, nodes
    assert nodes[MY_NODE]["local"] and not nodes[ALICE]["local"], nodes
    assert abs(nodes[ALICE]["position"]["latitude"] - 43.3311401) < 1e-6, nodes[ALICE]

    clients = await env.api("/clients")
    assert [c["port"] for c in clients] == sorted(env.ports), clients
    by_port = {c["port"]: c for c in clients}
    (conn,) = by_port[env.ports[0]]["connections"]
    assert conn["ready"] and conn["peer"].startswith("127.0.0.1:"), conn
    assert by_port[env.ports[1]]["connections"] == [], clients

    events = env.events()
    assert await asyncio.wait_for(events.get(), TIMEOUT) == "resync"
    env.radio.inject_text("seen by the panel")
    await a.expect(is_text("seen by the panel"))
    seen = set()
    while "message" not in seen:
        seen.add(await asyncio.wait_for(events.get(), TIMEOUT))
    # The text came from Alice by default: the node database moved too.
    assert "nodes" in seen, seen
    (message,) = await env.api("/messages?limit=1")
    assert message["text"] == "seen by the panel", message
    assert message["sent_by_port"] is None, message

    # The packet log has it, decoded, and the counters count it.
    log = await env.api(f"/packets?port=TEXT_MESSAGE&node=!{ALICE:08x}")
    assert log and log[0]["summary"] == "“seen by the panel”", log
    assert log[0]["origin"] == {"kind": "mesh"}, log[0]
    assert "packet" in seen, seen
    stats = await env.api("/stats")
    assert stats["counts"]["heard"] >= 1, stats
    assert any(p["port"] == "TEXT_MESSAGE" for p in stats["ports"]), stats

    # The configuration, as the protobufs describe it, and a node opened.
    config = await env.api("/radio/config")
    ids = [s["id"] for s in config["sections"]]
    assert "config.lora" in ids and "channel.0" in ids, ids
    alice = await env.api(f"/nodes/!{ALICE:08x}")
    assert alice["in_node_db"] and alice["traffic"]["packets"] >= 1, alice
    assert any(p["summary"] == "“seen by the panel”" for p in alice["packets"]), alice

    # What the splitter did: the app that connected is in its activity.
    activity = await env.api("/activity")
    assert any(e["message"] == "client connected" for e in activity), activity
    assert activity[0]["seq"] > activity[-1]["seq"], activity
    a.close()


async def test_panel_commands_reach_the_radio_alone(env: Env):
    a = await env.client()

    def admin_sent() -> list[admin_pb2.AdminMessage]:
        return [
            admin_pb2.AdminMessage.FromString(base64.b64decode(p["decoded"].get("payload", "")))
            for p in env.radio.received_packets()
            if p.get("decoded", {}).get("portnum") == "ADMIN_APP"
        ]

    assert await env.api_do("DELETE", f"/nodes/!{MY_NODE:08x}") == 400
    assert await env.api_do("DELETE", "/nodes/!00000099") == 404
    assert await env.api_do("DELETE", f"/nodes/!{BOB:08x}") == 202
    # The radio forgets him, and the node database read again says so.
    for _ in range(50):
        if BOB not in {n["num"] for n in await env.api("/nodes")}:
            break
        await asyncio.sleep(0.2)
    else:
        raise AssertionError("Bob still in the panel's nodes")
    assert [m.remove_by_nodenum for m in admin_sent()] == [BOB], admin_sent()

    assert await env.api_do("POST", "/radio/reboot") == 202
    for _ in range(25):
        if any(m.HasField("reboot_seconds") for m in admin_sent()):
            break
        await asyncio.sleep(0.2)
    assert [m.reboot_seconds for m in admin_sent() if m.HasField("reboot_seconds")] == [2]

    # What the radio answered the panel reached no app.
    await a.nothing(
        lambda m: m.WhichOneof("payload_variant") == "packet"
        and m.packet.decoded.portnum in (portnums_pb2.ROUTING_APP, portnums_pb2.ADMIN_APP)
    )
    a.close()


async def test_config_served_from_cache(env: Env):
    a = await env.client(handshake=False)
    b = await env.client(1, handshake=False)
    stream = await a.handshake(1234)
    await b.handshake(4321)
    kinds = [m.WhichOneof("payload_variant") for m in stream]
    assert kinds[0] == "my_info", kinds
    assert stream[0].my_info.my_node_num == MY_NODE
    for kind in ("metadata", "channel", "config", "moduleConfig"):
        assert kind in kinds, (kind, kinds)
    assert set(node_names(stream)) == {MY_NODE, 0x22222222, 0x33333333}
    assert len(env.radio.want_configs) == 1, env.radio.want_configs
    a.close()
    b.close()


async def test_special_nonces(env: Env):
    c = await env.client(handshake=False)
    only_config = await c.handshake(69420)
    assert set(node_names(only_config)) == {MY_NODE}
    assert "config" in [m.WhichOneof("payload_variant") for m in only_config]
    only_nodes = await c.handshake(69421)
    kinds = {m.WhichOneof("payload_variant") for m in only_nodes}
    assert kinds == {"node_info", "config_complete_id"}, kinds
    assert len(node_names(only_nodes)) == 3
    c.close()


async def test_incoming_text_fans_out(env: Env):
    a = await env.client()
    b = await env.client(1)
    env.radio.inject_text("hello mesh")
    await a.expect(is_text("hello mesh"))
    await b.expect(is_text("hello mesh"))
    a.close()
    b.close()


async def test_no_traffic_before_handshake(env: Env):
    a = await env.client(handshake=False)
    env.radio.inject_text("too early")
    await a.nothing()
    a.close()


async def test_send_routes_replies_and_echoes(env: Env):
    a = await env.client()
    b = await env.client(1)
    a.send_text("from a", 0x1001)
    await a.expect(is_queue_status(0x1001))
    await a.expect(is_response_to(0x1001))
    echo = await b.expect(is_text("from a"))
    assert getattr(echo.packet, "from") == MY_NODE
    assert echo.packet.id == 0x1001
    await b.nothing(lambda m: is_queue_status(0x1001)(m) or is_response_to(0x1001)(m))
    await a.nothing(is_text("from a"))
    a.close()
    b.close()


async def test_refused_packet_not_echoed(env: Env):
    a = await env.client()
    b = await env.client(1)
    a.send_text("nowhere", 0x2002, channel=9)
    status = await a.expect(is_queue_status(0x2002))
    assert status.queueStatus.res != 0
    await b.nothing(is_text("nowhere"))
    a.close()
    b.close()


async def test_packet_without_id_gets_one(env: Env):
    a = await env.client()
    a.send_text("no id", 0)
    status = await a.expect(lambda m: m.WhichOneof("payload_variant") == "queueStatus")
    assert status.queueStatus.mesh_packet_id != 0
    sent = env.radio.received_packets()[-1]
    assert sent["id"] == status.queueStatus.mesh_packet_id, sent
    a.close()


async def test_missed_messages_replayed(env: Env):
    a = await env.client()
    b = await env.client(1)
    b.close()
    await asyncio.sleep(0.3)
    env.radio.inject_text("while b was away")
    await a.expect(is_text("while b was away"))

    b = await env.client(1, handshake=False)
    await b.handshake()
    await b.expect(is_text("while b was away"))
    b.close()

    # Already delivered: not again.
    b = await env.client(1)
    await b.nothing(is_text("while b was away"))
    b.close()
    a.close()


async def test_own_messages_not_replayed(env: Env):
    a = await env.client()
    b = await env.client(1)
    b.send_text("b says", 0x3003)
    await a.expect(is_text("b says"))
    b.close()
    await asyncio.sleep(0.3)
    b = await env.client(1)
    await b.nothing(is_text("b says"))
    a.close()
    b.close()


async def test_new_node_reaches_cache(env: Env):
    a = await env.client()
    env.radio.inject_nodeinfo(0x44444444, "Carol")
    await a.expect(lambda m: getattr(m.packet, "from") == 0x44444444)
    await asyncio.sleep(0.3)
    b = await env.client(1, handshake=False)
    names = node_names(await b.handshake())
    assert names.get(0x44444444) == "Carol", names
    a.close()
    b.close()


async def test_local_admin_triggers_resync(env: Env):
    a = await env.client()
    admin = admin_pb2.AdminMessage(set_owner=mesh_pb2.User(long_name="Renamed Radio"))
    a.send(
        mesh_pb2.ToRadio(
            packet=mesh_pb2.MeshPacket(
                to=MY_NODE,
                id=0x4004,
                decoded=mesh_pb2.Data(
                    portnum=portnums_pb2.ADMIN_APP, payload=admin.SerializeToString()
                ),
            )
        )
    )
    await a.expect(is_queue_status(0x4004))
    for _ in range(50):
        if len(env.radio.want_configs) >= 2:
            break
        await asyncio.sleep(0.2)
    assert len(env.radio.want_configs) >= 2, env.radio.want_configs
    await asyncio.sleep(0.5)
    b = await env.client(1, handshake=False)
    names = node_names(await b.handshake())
    assert names[MY_NODE] == "Renamed Radio", names
    a.close()
    b.close()


async def test_settings_change_reboot_expected(env: Env):
    """The firmware reboots a few seconds after most settings changes: the
    splitter takes the loss for that, not for another client on the node,
    and comes back."""
    a = await env.client()
    admin = admin_pb2.AdminMessage(set_owner=mesh_pb2.User(long_name="Rebooting Radio"))
    a.send(
        mesh_pb2.ToRadio(
            packet=mesh_pb2.MeshPacket(
                to=MY_NODE,
                id=0x4005,
                decoded=mesh_pb2.Data(
                    portnum=portnums_pb2.ADMIN_APP, payload=admin.SerializeToString()
                ),
            )
        )
    )
    await a.expect(is_queue_status(0x4005))
    proxy_log = pathlib.Path(env.data_dir, "proxy.log")
    for _ in range(100):
        if "radio rebooting after a settings change" in proxy_log.read_text():
            break
        await asyncio.sleep(0.2)
    else:
        if not env.radio.events("power"):
            raise Skip("this fake-meshtastic does not reboot after settings changes")
        raise AssertionError("the radio rebooted, the splitter did not say so")
    assert "another client may" not in proxy_log.read_text()
    await env.wait_listening(env.ports[0], timeout=30)
    b = await env.client()
    names = node_names(await (await env.client(1, handshake=False)).handshake())
    assert names[MY_NODE] == "Rebooting Radio", names
    env.radio.inject_text("after the reboot")
    await b.expect(is_text("after the reboot"))
    b.close()


async def test_admin_response_to_requester_only(env: Env):
    a = await env.client()
    b = await env.client(1)
    req = admin_pb2.AdminMessage(get_owner_request=True)
    a.send(
        mesh_pb2.ToRadio(
            packet=mesh_pb2.MeshPacket(
                to=MY_NODE,
                id=0x5005,
                decoded=mesh_pb2.Data(
                    portnum=portnums_pb2.ADMIN_APP,
                    payload=req.SerializeToString(),
                    want_response=True,
                ),
            )
        )
    )
    await a.expect(is_response_to(0x5005))
    await b.nothing(is_response_to(0x5005))
    # A query changes nothing: no need to read the config back.
    await asyncio.sleep(4)
    assert len(env.radio.want_configs) == 1, env.radio.want_configs
    a.close()
    b.close()


async def test_radio_loss_closes_clients(env: Env):
    a = await env.client()
    await env.radio.stop()
    try:
        await a.expect(lambda m: False, timeout=3)
        raise AssertionError("client still open")
    except asyncio.IncompleteReadError:
        pass
    await asyncio.sleep(0.5)
    try:
        await Client.connect(env.ports[0])
        raise AssertionError("frontend still listening without radio")
    except OSError:
        pass

    await env.radio.start()
    await env.wait_listening(env.ports[0], timeout=15)
    b = await env.client()
    env.radio.inject_text("back again")
    await b.expect(is_text("back again"))
    b.close()


async def test_history_after_handshake(env: Env):
    c = await env.client(handshake=False)
    # The radio's own replay, oldest first: each node's packets carry when
    # it was last heard, Bob an hour ago, Alice ten minutes.
    history = await history_after_handshake(c)
    assert history == [
        "telemetry:device_metrics:33333333:80",
        "telemetry:environment_metrics:33333333",
        "position:22222222",
    ], history
    # Split handshakes get no history, like from the radio.
    history = await history_after_handshake(c, 69420)
    assert history == [], history
    history = await history_after_handshake(c, 69421)
    assert history == [], history
    c.close()


async def test_history_does_not_rewind_nodes(env: Env):
    c = await env.client(handshake=False)
    stream = await c.handshake()
    alice = next(m.node_info for m in stream if m.node_info.num == 0x22222222)
    # The radio says 10 minutes ago; Bob's replay, an hour old, is not hers.
    assert time.time() - alice.last_heard < 1800, alice.last_heard
    c.close()


async def test_history_follows_live_traffic(env: Env):
    a = await env.client()
    env.radio.inject_telemetry(0x33333333, 42)
    await a.expect(lambda m: is_history(m) and describe(m).endswith(":42"))
    b = await env.client(1, handshake=False)
    history = await history_after_handshake(b)
    assert "telemetry:device_metrics:33333333:42" in history, history
    assert "telemetry:device_metrics:33333333:80" not in history, history
    assert "telemetry:environment_metrics:33333333" in history, history
    a.close()
    b.close()


async def test_resync_replay_not_rebroadcast(env: Env):
    a = await env.client(handshake=False)
    assert len(await history_after_handshake(a)) == 3
    # Heard since: the radio replays their old data with a new id and rx_time.
    for src in (0x22222222, 0x33333333):
        env.radio.inject_text(f"hi from {src:x}", src=src)
        await a.expect(is_text(f"hi from {src:x}"))
    admin = admin_pb2.AdminMessage(set_owner=mesh_pb2.User(long_name="Again"))
    a.send(
        mesh_pb2.ToRadio(
            packet=mesh_pb2.MeshPacket(
                to=MY_NODE,
                id=0x6006,
                decoded=mesh_pb2.Data(
                    portnum=portnums_pb2.ADMIN_APP, payload=admin.SerializeToString()
                ),
            )
        )
    )
    for _ in range(50):
        if len(env.radio.want_configs) >= 2:
            break
        await asyncio.sleep(0.2)
    assert len(env.radio.want_configs) >= 2, env.radio.want_configs
    await a.nothing(is_history, wait=1.5)
    env.radio.inject_text("still live")
    await a.expect(is_text("still live"))
    a.close()


async def test_removed_node_leaves_history(env: Env):
    """A node removed from the radio isn't brought back by our history."""
    a = await env.client()
    admin = admin_pb2.AdminMessage(remove_by_nodenum=0x33333333)
    a.send(
        mesh_pb2.ToRadio(
            packet=mesh_pb2.MeshPacket(
                to=MY_NODE,
                id=0x7007,
                decoded=mesh_pb2.Data(
                    portnum=portnums_pb2.ADMIN_APP, payload=admin.SerializeToString()
                ),
            )
        )
    )
    for _ in range(50):
        if len(env.radio.want_configs) >= 2:
            break
        await asyncio.sleep(0.2)
    assert len(env.radio.want_configs) >= 2, env.radio.want_configs
    await asyncio.sleep(1)
    b = await env.client(handshake=False)
    assert await history_after_handshake(b) == ["position:22222222"]
    a.close()
    b.close()


async def test_reconnect_backs_off(env: Env):
    """Somebody using the node directly is kicked out less and less often."""

    async def connections(count, timeout):
        for _ in range(int(timeout / 0.1)):
            times = env.radio.connect_times
            if len(times) >= count:
                return times
            await asyncio.sleep(0.1)
        raise TimeoutError(f"no connection {count} to the radio")

    held = []
    delays = []
    for _ in range(2):
        before = len(env.radio.connect_times)
        # The newest connection wins, so this kicks the proxy out.
        _, w = await asyncio.open_connection("127.0.0.1", env.radio.port)
        held.append(w)
        await connections(before + 1, 2)
        times = await connections(before + 2, 20)
        delays.append(times[before + 1] - times[before])
    assert any(e.get("reason") == "taken_over" for e in env.radio.events("closed"))
    assert 4 <= delays[0] < 8, delays
    assert 9 <= delays[1] < 13, delays


async def test_texts_paced(env: Env):
    """Two clients talking at once both get through the radio's 2 s limit."""
    a = await env.client()
    b = await env.client(1)
    a.send_text("first", 0x8001)
    b.send_text("second", 0x8002)
    got_a, got_b = await asyncio.gather(collect(a, 4), collect(b, 4))
    for got, mine, theirs in ((got_a, 0x8001, "second"), (got_b, 0x8002, "first")):
        status = next(m for m in got if is_queue_status(mine)(m))
        assert status.queueStatus.res == 0, status
        assert not any(is_nak(mine, RATE_LIMIT_EXCEEDED)(m) for m in got), got
        assert any(is_text(theirs)(m) for m in got), got
    texts = [t for t, p in env.radio.accepted() if portnum(p) == "TEXT_MESSAGE_APP"]
    assert len(texts) == 2 and texts[1] - texts[0] >= 2, texts
    a.close()
    b.close()


async def test_rate_limited_text_not_echoed(env: Env):
    """A text the radio drops for its rate limit, despite a queued status,
    doesn't reach the other clients."""
    env.radio.command("radio pace_text=5")
    a = await env.client()
    b = await env.client(1)
    a.send_text("kept", 0x8101)
    a.send_text("dropped", 0x8102)
    await a.expect(is_nak(0x8102, RATE_LIMIT_EXCEEDED))
    await b.expect(is_text("kept"))
    await b.nothing(is_text("dropped"), wait=2)
    a.close()
    b.close()


async def test_duty_cycle_refuses_waiting(env: Env):
    """Over the duty cycle, waiting packets are refused at once, and the
    radio's notification only reaches their sender."""
    env.radio.command("radio duty_cycle_wait=5")
    a = await env.client()
    b = await env.client(1)
    ids = (0x8201, 0x8202, 0x8203)
    for n, pid in enumerate(ids):
        a.send_text(f"too much {n}", pid)
    got = await collect(a, wait=1.5)
    for pid in ids:
        status = next((m for m in got if is_queue_status(pid)(m)), None)
        assert status and status.queueStatus.res == DUTY_CYCLE_LIMIT, (pid, got)
        assert any(is_nak(pid, DUTY_CYCLE_LIMIT)(m) for m in got), (pid, got)
    assert any(is_notification(m) and m.clientNotification.reply_id == ids[0] for m in got)
    texts = [p for p in env.radio.received_packets() if portnum(p) == "TEXT_MESSAGE_APP"]
    assert len(texts) == 1, texts
    await b.nothing(
        lambda m: is_notification(m)
        or (m.WhichOneof("payload_variant") == "packet"
            and m.packet.decoded.portnum in (portnums_pb2.TEXT_MESSAGE_APP, portnums_pb2.ROUTING_APP))
    )
    a.close()
    b.close()


async def test_full_tx_queue_holds(env: Env):
    """Nothing goes to the radio while its TX queue is full."""
    env.radio.command("radio tx_queue_free=1")
    a = await env.client()
    a.send_text("last slot", 0x8301, to=0x22222222)
    status = await a.expect(is_queue_status(0x8301))
    assert status.queueStatus.res == 0 and status.queueStatus.free == 0
    a.send(get_owner(0x8302))
    await a.nothing(is_queue_status(0x8302), wait=1)
    assert not any(p.get("id") == 0x8302 for p in env.radio.received_packets())
    env.radio.command("radio tx_queue_free=null")
    await a.expect(is_response_to(0x8302))
    a.close()


TESTS = [
    test_panel_sees_what_the_core_sees,
    test_panel_commands_reach_the_radio_alone,
    test_config_served_from_cache,
    test_special_nonces,
    test_incoming_text_fans_out,
    test_no_traffic_before_handshake,
    test_send_routes_replies_and_echoes,
    test_refused_packet_not_echoed,
    test_packet_without_id_gets_one,
    test_missed_messages_replayed,
    test_own_messages_not_replayed,
    test_new_node_reaches_cache,
    test_local_admin_triggers_resync,
    test_settings_change_reboot_expected,
    test_admin_response_to_requester_only,
    test_radio_loss_closes_clients,
    test_history_after_handshake,
    test_history_does_not_rewind_nodes,
    test_history_follows_live_traffic,
    test_resync_replay_not_rebroadcast,
    test_removed_node_leaves_history,
    test_reconnect_backs_off,
    test_texts_paced,
    test_rate_limited_text_not_echoed,
    test_duty_cycle_refuses_waiting,
    test_full_tx_queue_holds,
]


async def main() -> int:
    if not os.path.exists(BINARY):
        log.error("%s not found, run `cargo build` first", BINARY)
        return 1
    global PANEL
    PANEL = has_panel()
    if not FAKE or not os.path.exists(FAKE):
        log.error(
            "fake-meshtastic not found: set FAKE_MESHTASTIC or put it on the PATH "
            "(meshctl's release archive meshctl-fakes-*, or `cargo build -p meshctl-fakes` there)"
        )
        return 1
    failed, skipped = [], []
    for test in TESTS:
        try:
            async with Env() as env:
                await test(env)
            log.info("PASS %s", test.__name__)
        except Skip as e:
            log.info("SKIP %s: %s", test.__name__, e)
            skipped.append(test.__name__)
        except Exception as e:
            log.error("FAIL %s: %r", test.__name__, e)
            failed.append(test.__name__)
    ran = len(TESTS) - len(skipped)
    log.info(
        "%d/%d passed%s", ran - len(failed), ran,
        f", {len(skipped)} skipped" if skipped else "",
    )
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
