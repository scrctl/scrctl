"""Single-client GameStream test host. Only synthetic data on IPv4 loopback."""

import argparse
import asyncio
import datetime as dt
import hashlib
import hmac
import ipaddress
import json
import re
import secrets
import ssl
import tempfile
import uuid
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit

from cryptography import x509
from cryptography.exceptions import InvalidSignature, UnsupportedAlgorithm
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding, rsa
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

from streaming import ADDRESS, Streams


def identity():
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    name = x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, "Scrctl lab")])
    now = dt.datetime.now(dt.timezone.utc)
    cert = (x509.CertificateBuilder()
            .subject_name(name).issuer_name(name)
            .public_key(key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(now - dt.timedelta(minutes=1))
            .not_valid_after(now + dt.timedelta(hours=24))
            .add_extension(x509.SubjectAlternativeName(
                [x509.IPAddress(ipaddress.ip_address(ADDRESS))]), critical=False)
            .sign(key, hashes.SHA256()))
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.verify_mode = ssl.CERT_REQUIRED
    # Remove both files before opening the first listening socket.
    with tempfile.TemporaryDirectory() as tmp:
        pem = Path(tmp) / "ephemeral.pem"
        pem.write_bytes(cert.public_bytes(serialization.Encoding.PEM) +
                        key.private_bytes(serialization.Encoding.PEM,
                                          serialization.PrivateFormat.PKCS8,
                                          serialization.NoEncryption()))
        tls.load_cert_chain(pem)
    return key, cert, tls


def binary(value, length):
    data = bytes.fromhex(value)
    if len(data) != length:
        raise ValueError("unexpected field size")
    return data


def xml(status=200, **fields):
    root = ET.Element("root", status_code=str(status))
    for name, value in fields.items():
        element = ET.SubElement(root, name)
        if isinstance(value, dict):
            for child, item in value.items():
                ET.SubElement(element, child).text = str(item)
        else:
            element.text = str(value)
    return ET.tostring(root, encoding="utf-8", xml_declaration=True)


class Pairing:
    """One pending handshake. Never enroll a certificate before both proofs pass."""

    def __init__(self, fields, pin):
        self.client = fields["uniqueid"]
        self.cert = x509.load_pem_x509_certificate(bytes.fromhex(fields["clientcert"]))
        salt = binary(fields["salt"], 16)
        key = hashlib.sha256(salt + pin.encode("ascii")).digest()[:16]
        self.cipher = Cipher(algorithms.AES(key), modes.ECB())
        self.secret = secrets.token_bytes(16)
        self.challenge = secrets.token_bytes(16)
        self.phase = 2

    def respond(self, fields, host):
        if self.client != fields["uniqueid"]:
            raise ValueError("client changed")
        if self.phase == 2:
            challenge = self.cipher.decryptor().update(binary(fields["clientchallenge"], 16))
            proof = hashlib.sha256(challenge + host.cert.signature + self.secret).digest()
            response = self.cipher.encryptor().update(proof + self.challenge)
            self.phase = 3
            return xml(paired=1, challengeresponse=response.hex())
        if self.phase == 3:
            self.proof = self.cipher.decryptor().update(binary(fields["serverchallengeresp"], 32))
            signed = host.key.sign(self.secret, padding.PKCS1v15(), hashes.SHA256())
            self.phase = 4
            return xml(paired=1, pairingsecret=(self.secret + signed).hex())
        signed = bytes.fromhex(fields["clientpairingsecret"])
        secret, signature = signed[:16], signed[16:]
        expected = hashlib.sha256(self.challenge + self.cert.signature + secret).digest()
        if not hmac.compare_digest(self.proof, expected):
            raise InvalidSignature()
        key = self.cert.public_key()
        if isinstance(key, ec.EllipticCurvePublicKey):
            key.verify(signature, secret, ec.ECDSA(hashes.SHA256()))
        elif isinstance(key, rsa.RSAPublicKey):
            key.verify(signature, secret, padding.PKCS1v15(), hashes.SHA256())
        else:
            raise InvalidSignature()
        host.tls.load_verify_locations(cadata=self.cert.public_bytes(serialization.Encoding.PEM).decode())
        host.trusted = self.cert.public_bytes(serialization.Encoding.DER)
        host.pairing = None
        return xml(paired=1)


class Host:
    def __init__(self, port, pin, event):
        self.port, self.pin, self.event = port, pin, event
        self.key, self.cert, self.tls = identity()
        self.host_id = str(uuid.uuid4())
        self.trusted = self.pairing = None
        self.streams = Streams(port, event)

    def request(self, target, peer):
        url = urlsplit(target)
        fields = dict(parse_qsl(url.query, max_num_fields=64))
        secure = peer is not None
        if secure and peer != self.trusted:
            return xml(403)
        if url.path == "/serverinfo":
            paired = int(secure and bool(fields.get("uniqueid")))
            game = int(self.streams.app_running)
            self.event("serverinfo", paired=paired, current_game=game)
            return xml(hostname="Scrctl lab", uniqueid=self.host_id, appversion="7.1.431.-1",
                       GfeVersion="3.23.0.74", HttpsPort=self.port - 5, ExternalPort=self.port,
                       LocalIP=ADDRESS, ServerCodecModeSupport=1, PairStatus=paired, currentgame=game,
                       state="SUNSHINE_SERVER_BUSY" if game else "SUNSHINE_SERVER_FREE")
        if url.path == "/pair":
            phrase = fields.get("phrase")
            if not fields.get("uniqueid"):
                return xml(400, paired=0)
            if secure and phrase == "pairchallenge":
                self.event("pair", phase=5)
                return xml(paired=1)
            if not secure and phrase == "getservercert":
                self.pairing = Pairing(fields, self.pin)
                self.event("pair", phase=1)
                return xml(paired=1, plaincert=self.cert.public_bytes(serialization.Encoding.PEM).hex())
            if not secure and self.pairing:
                phase = self.pairing.phase
                response = self.pairing.respond(fields, self)
                self.event("pair", phase=phase)
                return response
            return xml(403, paired=0)
        if not secure:
            return xml(403)
        if url.path == "/applist":
            self.event("applist")
            return xml(App={"AppTitle": "Test Pattern", "ID": 1, "IsHdrSupported": 0})
        if url.path in ("/launch", "/resume"):
            launch = url.path == "/launch"
            if launch:
                if fields["appid"] != "1" or fields["localAudioPlayMode"] not in ("0", "1"):
                    return xml(400)
                if self.streams.app_running:
                    return xml(400, gamesession=0)
            elif not self.streams.app_running:
                return xml(503, resume=0)
            if int(fields.get("corever", "0")) < 1:
                return xml(400)
            key = binary(fields["rikey"], 16)
            self.streams.launch(key, int(fields["rikeyid"]) & 0xffffffff)
            self.event(url.path[1:])
            return xml(sessionUrl0=f"rtspenc://{ADDRESS}:{self.port + 21}",
                       **{"gamesession" if launch else "resume": 1})
        return xml(404)

    async def http(self, reader, writer):
        try:
            request = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            method, target, _ = request.split(b"\r\n", 1)[0].decode("ascii").split()
            tls = writer.get_extra_info("ssl_object")
            peer = tls.getpeercert(binary_form=True) if tls else None
            try:
                body = self.request(target, peer) if method == "GET" else xml(405)
            except (InvalidSignature, UnsupportedAlgorithm, ValueError, KeyError, ssl.SSLError):
                self.pairing = None
                self.event("rejected")
                body = xml(400, paired=0)
            writer.write(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/xml\r\n"
                         + f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
            await writer.drain()
        except (ValueError, asyncio.LimitOverrunError, OSError, EOFError, asyncio.TimeoutError):
            self.event("http_error")
        finally:
            writer.close()

    async def serve(self, enet):
        async with (await asyncio.start_server(self.http, ADDRESS, self.port, limit=16384),
                    await asyncio.start_server(self.http, ADDRESS, self.port - 5, ssl=self.tls,
                                               ssl_handshake_timeout=5, limit=16384)):
            await self.streams.serve(enet)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=47989, help="HTTP base port")
    parser.add_argument("--pin", required=True, help="four-digit synthetic test PIN")
    parser.add_argument("--events", type=Path, help="also append events to JSONL")
    parser.add_argument("--enet", type=Path, help="path to the compiled lab-enet helper")
    parser.add_argument("--stress", action="store_true", help="send 60 s of media with deterministic loss and video outages")
    options = parser.parse_args()
    if not 1029 <= options.port <= 65514 or not re.fullmatch("[0-9]{4}", options.pin):
        parser.error("expected a four-digit test PIN and a base port in 1029..65514")

    def event(name, **data):
        line = json.dumps({"event": name, **data})
        print(line, flush=True)
        if options.events:
            with options.events.open("a", encoding="utf-8") as sink:
                print(line, file=sink)

    try:
        host = Host(options.port, options.pin, event)
        host.streams.stress = options.stress
        asyncio.run(host.serve(options.enet))
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
