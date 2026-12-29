"""Self-test the fixture with an ephemeral client, without any Scrctl library."""

import asyncio
import datetime as dt
import hashlib
import http.client
import secrets
import ssl
import struct
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import urlencode

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

from host import Host
from media import patterns, audio_packets, video_packets
from streaming import ADDRESS, Session


class PairingTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.host = Host(47989, "0123", lambda *args, **kwargs: None)
        self.ports = {}
        for secure in (False, True):
            server = await asyncio.start_server(self.host.http, ADDRESS, 0,
                                                ssl=self.host.tls if secure else None)
            self.addAsyncCleanup(server.wait_closed)
            self.addCleanup(server.close)
            self.ports[secure] = server.sockets[0].getsockname()[1]

    async def get(self, path, context=None, **fields):
        def exchange():
            conn = (http.client.HTTPSConnection(ADDRESS, self.ports[True], timeout=3, context=context)
                    if context else http.client.HTTPConnection(ADDRESS, self.ports[False], timeout=3))
            try:
                query = urlencode(dict(uniqueid="local-test", **fields))
                conn.request("GET", f"/{path}?{query}")
                return ET.fromstring(conn.getresponse().read())
            finally:
                conn.close()
        return await asyncio.to_thread(exchange)

    async def pair(self, pin):
        key = ec.generate_private_key(ec.SECP256R1())
        name = x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, "lab test client")])
        now = dt.datetime.now(dt.timezone.utc)
        cert = (x509.CertificateBuilder().subject_name(name).issuer_name(name)
                .public_key(key.public_key()).serial_number(x509.random_serial_number())
                .not_valid_before(now - dt.timedelta(minutes=1))
                .not_valid_after(now + dt.timedelta(minutes=10)).sign(key, hashes.SHA256()))
        pem = cert.public_bytes(serialization.Encoding.PEM)
        salt = secrets.token_bytes(16)
        response = await self.get("pair", phrase="getservercert", salt=salt.hex(), clientcert=pem.hex())
        server_pem = bytes.fromhex(response.findtext("plaincert"))
        server = x509.load_pem_x509_certificate(server_pem)
        aes = Cipher(algorithms.AES(hashlib.sha256(salt + pin).digest()[:16]), modes.ECB())
        random = secrets.token_bytes(16)
        response = await self.get("pair", clientchallenge=aes.encryptor().update(random).hex())
        proof = aes.decryptor().update(bytes.fromhex(response.findtext("challengeresponse")))
        secret = secrets.token_bytes(16)
        digest = hashlib.sha256(proof[32:] + cert.signature + secret).digest()
        response = await self.get("pair", serverchallengeresp=aes.encryptor().update(digest).hex())
        signed = bytes.fromhex(response.findtext("pairingsecret"))
        server.public_key().verify(signed[16:], signed[:16], padding.PKCS1v15(), hashes.SHA256())
        valid = proof[:32] == hashlib.sha256(random + server.signature + signed[:16]).digest()
        signed = secret + key.sign(secret, ec.ECDSA(hashes.SHA256()))
        response = await self.get("pair", clientpairingsecret=signed.hex())
        self.assertEqual(response.findtext("paired"), str(int(valid)))
        if not valid:
            return None
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cadata=server_pem.decode())
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "client.pem"
            path.write_bytes(pem + key.private_bytes(serialization.Encoding.PEM,
                                                    serialization.PrivateFormat.PKCS8,
                                                    serialization.NoEncryption()))
            context.load_cert_chain(path)
        return context

    async def test_pin_mtls_and_app_lifecycle(self):
        self.assertEqual((await self.get("serverinfo")).findtext("PairStatus"), "0")
        self.assertIsNone(await self.pair(b"0124"))
        self.assertIsNone(self.host.trusted)
        tls = await self.pair(b"0123")
        self.assertIsNotNone(tls)
        self.assertEqual((await self.get("pair", tls, phrase="pairchallenge")).findtext("paired"), "1")
        self.assertEqual((await self.get("serverinfo", tls)).findtext("PairStatus"), "1")
        self.assertEqual((await self.get("applist")).get("status_code"), "403")
        self.assertEqual((await self.get("applist", tls)).findtext("App/ID"), "1")
        self.assertEqual((await self.get("resume", tls)).findtext("resume"), "0")
        key = secrets.token_hex(16)
        launch = await self.get("launch", tls, appid=1, localAudioPlayMode=0, corever=1,
                                rikey=key, rikeyid=12)
        self.assertEqual(launch.findtext("gamesession"), "1")
        self.assertEqual(launch.findtext("sessionUrl0"), "rtspenc://127.0.0.1:48010")
        reused = await self.get("resume", tls, corever=1, rikey=key, rikeyid=13)
        self.assertEqual(reused.get("status_code"), "400")
        resumed = await self.get("resume", tls, corever=1, rikey=secrets.token_hex(16), rikeyid=13)
        self.assertEqual(resumed.findtext("resume"), "1")


class MediaTest(unittest.TestCase):
    def test_decrypt_and_decode_chart(self):
        session = Session(secrets.token_bytes(16), 42)
        session.size, session.fps = 1024, 30
        frames = patterns(1280, 720)
        packets = next(video_packets(session, frames))
        self.assertGreater(len(packets), 1)
        frame = bytearray()
        for packet in packets:
            clear = session.aead.decrypt(packet[:12], packet[32:] + packet[16:32], None)
            self.assertEqual(len(clear), 1040)
            frame.extend(clear[32:])
        last = struct.unpack_from("<H", frame, 4)[0]
        size = (len(packets) - 1) * 1008 + last
        self.assertEqual(frame[8:size], frames[0])
        result = subprocess.run(["ffmpeg", "-loglevel", "error", "-f", "h264", "-i", "pipe:0",
                                 "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"],
                                input=bytes(frame[8:size]), stdout=subprocess.PIPE, check=True, timeout=10)
        pixels = result.stdout
        self.assertEqual(len(pixels), 1280 * 720)
        self.assertLess(pixels[0], 64)
        self.assertGreater(pixels[360 * 1280 + 640], 220)

    def test_encrypted_stereo_silence(self):
        session = Session(secrets.token_bytes(16), 0xffffffff)
        audio = audio_packets(session)
        for seq in range(3):
            packet = next(audio)[0]
            self.assertEqual(struct.unpack(">BBHII", packet[:12]), (128, 97, seq, 5 * seq, 0))
            iv = struct.pack(">I12x", (seq - 1) & 0xffffffff)
            cipher = Cipher(algorithms.AES(session.key), modes.CBC(iv)).decryptor()
            self.assertEqual(cipher.update(packet[12:]), b"\xec\xff\xfe" + b"\x0d" * 13)
        fourth, first_repair, second_repair = next(audio)
        self.assertEqual(fourth[1:4], b"\x61\x00\x03")
        for index, packet in enumerate((first_repair, second_repair)):
            self.assertEqual(len(packet), 40)
            self.assertEqual(packet[:4], bytes([0x80, 127, 0, 4 + index]))
            self.assertEqual(packet[12:16], bytes([index, 97, 0, 0]))
