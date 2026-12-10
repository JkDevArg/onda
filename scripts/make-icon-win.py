#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Genera resources/windows/onda.ico (16, 32, 48, 256 px) sin dependencias.

Ícono propio de Onda: una onda blanca sobre un cuadrado redondeado azul
oscuro. No se parece al ícono de Midulive (lo exige NOTICE.md).
"""
import math, struct, zlib, pathlib

BG = (16, 42, 94)
FG = (255, 255, 255)

def pixel(x, y, n):
    # coordenadas normalizadas 0..1 con supermuestreo 4x4 para suavizar bordes
    cov_bg = cov_fg = 0.0
    for sy in range(4):
        for sx in range(4):
            u = (x + (sx + 0.5) / 4) / n
            v = (y + (sy + 0.5) / 4) / n
            # cuadrado redondeado (radio 22 %)
            r = 0.22
            dx = max(abs(u - 0.5) - (0.5 - r), 0)
            dy = max(abs(v - 0.5) - (0.5 - r), 0)
            if dx * dx + dy * dy <= r * r:
                cov_bg += 1
                # onda senoidal de grosor 0.09, dos periodos entre 0.18 y 0.82
                if 0.16 <= u <= 0.84:
                    wy = 0.5 + 0.14 * math.sin((u - 0.16) / 0.68 * 2 * math.pi * 1.5)
                    if abs(v - wy) <= 0.055:
                        cov_fg += 1
    a = cov_bg / 16
    t = cov_fg / max(cov_bg, 1)
    rgb = tuple(round(BG[i] * (1 - t) + FG[i] * t) for i in range(3))
    return rgb + (round(a * 255),)

def png(n):
    raw = b"".join(b"\x00" + b"".join(bytes(pixel(x, y, n)) for x in range(n)) for y in range(n))
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    ihdr = struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")

def main():
    sizes = [16, 32, 48, 256]
    images = [png(n) for n in sizes]
    header = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    entries = b""
    for n, data in zip(sizes, images):
        entries += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    out = pathlib.Path(__file__).resolve().parent.parent / "resources" / "windows" / "onda.ico"
    out.write_bytes(header + entries + b"".join(images))
    (out.parent / "onda-256.png").write_bytes(images[-1])
    print(out)

if __name__ == "__main__":
    main()
