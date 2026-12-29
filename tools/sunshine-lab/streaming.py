"""Encrypted RTSP negotiation and synthetic, one-way loopback media."""

import asyncio
import hashlib
import secrets
import struct
import subprocess
from contextlib import AsyncExitStack

from cryptography.exceptions import InvalidTag
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

from media import audio_packets, video_packets, patterns

ADDRESS = "127.0.0.1"
OFFSETS = {"audio": 11, "video": 9, "control": 10}
ORDER = ("OPTIONS", "DESCRIBE", "audio", "video", "control", "ANNOUNCE", "PLAY")
DESCRIPTION = (b"a=x-ss-general.featureFlags:0\r\n"
               b"a=x-ss-general.encryptionSupported:7\r\n"
               b"a=x-ss-general.encryptionRequested:7\r\n"
               b"sprop-parameter-sets=AAAAAU\r\n"
               b"a=fmtp:97 surround-params=21101\r\n")


def require(condition):
    if not condition:
        raise ValueError("unexpected protocol field")


class Session:
    def __init__(self, key, key_id):
        self.key, self.key_id, self.aead = key, key_id, AESGCM(key)
        self.session_id = secrets.token_hex(6).upper()
        self.ping = secrets.token_hex(8).upper()
        self.connect = secrets.randbits(32)
        self.step = 0
        self.peers = {}
        self.connected = False
        self.control_types = set()
        self.started = asyncio.Event()

    def announce(self, body):
        sdp = dict(line[2:].split(":", 1) for line in body.decode("ascii").splitlines()
                   if line.startswith("a=") and ":" in line)
        values = {name: int(sdp[name]) for name in (
            "x-nv-audio.surround.numChannels", "x-nv-audio.surround.channelMask",
            "x-nv-audio.surround.AudioQuality", "x-nv-aqos.packetDuration",
            "x-nv-general.useReliableUdp", "x-ss-general.encryptionEnabled",
            "x-nv-vqos[0].fec.minRequiredFecPackets", "x-ml-general.featureFlags",
            "x-nv-vqos[0].bw.maximumBitrateKbps", "x-nv-vqos[0].bitStreamFormat",
            "x-nv-video[0].packetSize", "x-nv-video[0].maxFPS",
            "x-nv-video[0].clientViewportWd", "x-nv-video[0].clientViewportHt",
            "x-nv-video[0].videoEncoderSlicesPerFrame", "x-nv-video[0].maxNumReferenceFrames",
            "x-nv-video[0].encoderCscMode", "x-nv-video[0].dynamicRangeMode")}
        require(values["x-nv-audio.surround.numChannels"] == 2)
        require(values["x-nv-aqos.packetDuration"] == 5)
        require(values["x-nv-general.useReliableUdp"] == 13)
        require(values["x-ss-general.encryptionEnabled"] == 7)
        require(values["x-ml-general.featureFlags"] & 2)
        require(values["x-nv-vqos[0].bitStreamFormat"] == 0)
        self.size = values["x-nv-video[0].packetSize"]
        self.fps = values["x-nv-video[0].maxFPS"]
        self.width = values["x-nv-video[0].clientViewportWd"]
        self.height = values["x-nv-video[0].clientViewportHt"]
        require(256 <= self.size <= 1500 and 1 <= self.fps <= 120)
        require(64 <= self.width <= 1920 and 64 <= self.height <= 1080)
        require(self.width % 2 == self.height % 2 == 0)

    def answer(self, raw, port):
        lines, body = raw.split(b"\r\n\r\n", 1)
        first, *headers = lines.decode("ascii").split("\r\n")
        method, uri, version = first.split()
        fields = {k.lower(): v.strip() for k, v in (line.split(":", 1) for line in headers)}
        require(version == "RTSP/1.0" and int(fields["cseq"]) == self.step + 1)
        require(int(fields["x-gs-clientversion"]) > 0)
        require(int(fields.get("content-length", 0)) == len(body))
        name = uri.split("streamid=", 1)[1].split("/")[0] if method == "SETUP" else method
        require(name == ORDER[self.step])
        response = ["RTSP/1.0 200 OK", f"CSeq: {self.step + 1}"]
        if name in OFFSETS:
            response.extend([f"Session: {self.session_id};timeout = 90",
                             f"Transport: server_port={port + OFFSETS[name]}",
                             f"X-SS-Connect-Data: {self.connect}" if name == "control"
                             else f"X-SS-Ping-Payload: {self.ping}"])
        if name in ("ANNOUNCE", "PLAY"):
            require(fields["session"].split(";")[0] == self.session_id)
        if name == "ANNOUNCE":
            self.announce(body)
        return ("\r\n".join(response) + "\r\n\r\n").encode() + (
            DESCRIPTION if name == "DESCRIBE" else b"")

    def control(self, wire):
        typ, size, seq = struct.unpack_from("<HHI", wire)
        require(typ == 1 and size == len(wire) - 4)
        nonce = struct.pack("<I6x2s", seq, b"CC")
        clear = self.aead.decrypt(nonce, wire[24:] + wire[8:24], None)
        kind, length = struct.unpack_from("<HH", clear)
        require(length == len(clear) - 4)
        return kind  # No input interpretation or injection.


class MediaSink(asyncio.DatagramProtocol):
    def __init__(self, owner, kind):
        self.owner, self.kind = owner, kind

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, addr):
        session = self.owner.session
        if (addr[0] != ADDRESS or not session or session.step != len(ORDER) or
                len(data) != 20 or data[:16] != session.ping.encode()):
            return
        if self.kind not in session.peers:
            session.peers[self.kind] = addr
            self.owner.event("ping", stream=self.kind)
            self.owner.start(self.send(session, addr))

    async def send(self, session, addr):
        try:
            await asyncio.wait_for(session.started.wait(), 5)
        except TimeoutError:
            self.owner.event("control_timeout", stream=self.kind)
            return
        if session is not self.owner.session:
            return
        if self.kind == "video":
            try:
                frames = await asyncio.to_thread(patterns, session.width, session.height)
            except (OSError, subprocess.SubprocessError) as err:
                self.owner.event("encoder_error", reason=type(err).__name__)
                return
            packets = video_packets(session, frames)
            rate = session.fps
        else:
            packets = audio_packets(session)
            rate = 200
        clock = asyncio.get_running_loop().time
        start = clock()
        sent = 0
        for index in range(rate * (60 if self.owner.stress else 30)):
            if session is not self.owner.session:
                return
            batch = next(packets)
            if self.owner.stress:
                # Advance sequence numbers even while dropping packets. Keep
                # both repair packets for the missing Opus frame in each 20.
                if self.kind == "audio" and index % 20 == 10:
                    batch = []
                if self.kind == "video" and index // rate % 20 in (7, 8):
                    batch = []
            for packet in batch:
                self.transport.sendto(packet, addr)
            if batch:
                sent += 1
            if not index or (index + 1) % (rate * 5) == 0:
                self.owner.event(self.kind, count=sent)
            await asyncio.sleep(max(0, start + (index + 1) / rate - clock()))


class Streams:
    def __init__(self, port, event):
        self.port, self.event = port, event
        self.session = None
        self.tasks = set()
        self.enet_enabled = False
        self.stress = False
        self.used_key_hashes = set()

    @property
    def app_running(self):
        return bool(self.used_key_hashes)

    def start(self, coro):
        task = asyncio.create_task(coro)
        self.tasks.add(task)
        task.add_done_callback(self.tasks.discard)

    def launch(self, key, key_id):
        # All stream counters restart at zero, even after a clean disconnect.
        fingerprint = hashlib.sha256(key).digest()
        require(fingerprint not in self.used_key_hashes)
        self.used_key_hashes.add(fingerprint)
        self.session = Session(key, key_id)
        if not self.enet_enabled:
            self.session.started.set()

    async def rtsp(self, reader, writer):
        session = self.session
        try:
            require(session is not None and session.step < len(ORDER))
            async with asyncio.timeout(5):
                length, seq = struct.unpack(">II", await reader.readexactly(8))
                require(0x80000000 < length <= 0x80004000 and seq == session.step + 1)
                tag = await reader.readexactly(16)
                cipher = await reader.readexactly(length & 0x7fffffff)
            require(session is self.session and seq == session.step + 1)
            nonce = struct.pack("<I6x", seq)
            raw = session.aead.decrypt(nonce + b"CR", cipher + tag, None)
            reply = session.answer(raw, self.port)
            sealed = session.aead.encrypt(nonce + b"HR", reply, None)
            self.event("rtsp", step=ORDER[session.step])
            session.step += 1
            writer.write(struct.pack(">II", len(reply) | 0x80000000, seq) +
                         sealed[-16:] + sealed[:-16])
            await writer.drain()
        except (InvalidTag, ValueError, KeyError, IndexError, EOFError, OSError, TimeoutError) as err:
            self.event("rtsp_error", reason=type(err).__name__)
        finally:
            writer.close()

    async def enet(self, helper):
        while line := await helper.stdout.readline():
            session = self.session
            if not session or session.step != len(ORDER):
                continue
            try:
                if line.startswith(b"connect "):
                    session.connected = int(line.split()[1]) == session.connect
                    self.event("control_connect", valid=session.connected)
                elif line == b"disconnect\n" and session.connected:
                    self.event("control_disconnect")
                    self.session = None  # Keep the application available to /resume.
                elif session.connected:
                    kind = session.control(bytes.fromhex(line.decode("ascii")))
                    if kind not in session.control_types:
                        session.control_types.add(kind)
                        self.event("control", kind=f"0x{kind:04x}")
                        if {0x0302, 0x0307} <= session.control_types:
                            session.started.set()
            except (InvalidTag, ValueError, struct.error):
                self.event("control_error")
        raise RuntimeError("ENet helper stopped")

    async def serve(self, enet):
        loop = asyncio.get_running_loop()
        self.enet_enabled = bool(enet)
        async with AsyncExitStack() as stack:
            await stack.enter_async_context(await asyncio.start_server(
                self.rtsp, ADDRESS, self.port + 21))
            for kind in ("video", "audio"):
                transport, _ = await loop.create_datagram_endpoint(
                    lambda: MediaSink(self, kind), local_addr=(ADDRESS, self.port + OFFSETS[kind]))
                stack.callback(transport.close)
            if enet:
                helper = await asyncio.create_subprocess_exec(
                    str(enet.resolve()), str(self.port + OFFSETS["control"]),
                    stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
                stack.push_async_callback(helper.wait)
                stack.callback(helper.stdin.close)
                if await asyncio.wait_for(helper.stdout.readline(), 5) != b"ready\n":
                    raise RuntimeError("ENet bind failed")
            self.event("ready", address=f"{ADDRESS}:{self.port}", enet=bool(enet))
            if enet:
                await self.enet(helper)
            else:
                await asyncio.Future()
