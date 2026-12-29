"""Small all-IDR test chart and 5 ms stereo Opus silence. No capture APIs."""

import functools
import struct
import subprocess

from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes


@functools.lru_cache(maxsize=2)
def patterns(width, height):
    def chart(color):
        source = (f"color=c={color}:size={width}x{height},"
                  "drawbox=x=iw/4:y=ih/4:w=iw/2:h=ih/2:color=white:t=fill")
        return subprocess.run([
            "ffmpeg", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", source,
            "-frames:v", "1", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-threads", "1",
            "-profile:v", "baseline", "-preset", "ultrafast", "-tune", "zerolatency",
            "-bsf:v", "filter_units=remove_types=6", "-f", "h264", "pipe:1",
        ], stdout=subprocess.PIPE, check=True, timeout=10).stdout
    return chart("navy"), chart("green")


def video_packets(session, frames):
    capacity = session.size - 16
    number = 0
    seq = 0
    while True:
        frame = frames[(number // session.fps) % len(frames)]
        last = (len(frame) + 7) % capacity + 1
        data = struct.pack("<B2xBH2x", 1, 2, last) + frame
        count = (len(data) + capacity - 1) // capacity
        number += 1
        stamp = (number * 90000 // session.fps) & 0xffffffff
        packets = []
        for i in range(count):
            flags = 1 | (4 if i == 0 else 0) | (2 if i + 1 == count else 0)
            # One video FEC block per frame; no parity packets on loopback.
            rtp = struct.pack(">BBHI8x", 0x90, 0, seq & 0xffff, stamp)
            header = struct.pack("<IIBxBxI", (seq << 8) & 0xffffffff, number,
                                 flags, 0x10, (count << 22) | (i << 12))
            clear = rtp + header + data[i * capacity:(i + 1) * capacity].ljust(capacity, b"\0")
            nonce = struct.pack("<Q3xc", seq, b"V")
            sealed = session.aead.encrypt(nonce, clear, None)
            packets.append(nonce + struct.pack("<I", number) + sealed[-16:] + sealed[:-16])
            seq += 1
        yield packets


def audio_parity(block, base):
    # GameStream stereo FEC is a fixed (4 data + 2 repair) Reed-Solomon code.
    rows = (bytes.fromhex("77 40 38 0e"), bytes.fromhex("c7 a7 0d 6c"))
    for index, row in enumerate(rows):
        parity = bytearray(len(block[0]))
        for coefficient, payload in zip(row, block):
            for offset, value in enumerate(payload):
                for bit in range(8):
                    if coefficient & (1 << bit):
                        parity[offset] ^= value
                    value = (value << 1) ^ (0x11d if value & 0x80 else 0)
        rtp = struct.pack(">BBH8x", 0x80, 127, (base + 4 + index) & 0xffff)
        yield rtp + struct.pack(">BBHI4x", index, 97, base, base * 5) + parity


def audio_packets(session):
    # 48 kHz, two channels, one 5 ms Opus silence frame plus PKCS#7 padding.
    silence = b"\xec\xff\xfe" + b"\x0d" * 13
    block = []
    for seq in range(65536):
        iv = struct.pack(">I12x", (session.key_id + seq) & 0xffffffff)
        cipher = Cipher(algorithms.AES(session.key), modes.CBC(iv)).encryptor()
        header = struct.pack(">BBHII", 0x80, 97, seq, seq * 5, 0)
        block.append(cipher.update(silence) + cipher.finalize())
        packets = [header + block[-1]]
        if len(block) == 4:
            packets.extend(audio_parity(block, seq - 3))
            block.clear()
        yield packets
