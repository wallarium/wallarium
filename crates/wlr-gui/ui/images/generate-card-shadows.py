#!/usr/bin/env python3
"""Regenerate the 2× catalog card shadows using only the Python standard library."""

import math
from pathlib import Path
import struct
import zlib


SCALE = 2
CARD_RADIUS = 14


def gaussian_kernel(sigma):
    """Use the renderer's three-sigma Gaussian kernel."""
    reach = 3 * sigma
    weights = [math.exp(-0.5 * (offset / sigma) ** 2) for offset in range(-reach, reach + 1)]
    total = sum(weights)
    return [weight / total for weight in weights]


def blur_rows(rows, kernel):
    taps = len(kernel)
    padding = [0.0] * (taps // 2)
    for row in rows:
        padded = [*padding, *row, *padding]
        yield [
            sum(value * weight for value, weight in zip(padded[x : x + taps], kernel))
            for x in range(len(row))
        ]


def shadow_alpha(sigma, alpha):
    reach = 3 * sigma
    pad = (reach + 2) * SCALE
    radius = CARD_RADIUS * SCALE
    # Keep a flat strip between the two rounded corners and their blur kernels.
    body = 2 * (CARD_RADIUS + reach + 2) * SCALE
    size = body + 2 * pad
    distances = [
        [
            max(radius - sample, sample - (body - radius), 0) ** 2
            for sample in (position + 0.25, position + 0.75)
        ]
        for position in range(body)
    ]
    mask = [[0.0] * size for _ in range(size)]
    for y, ys in enumerate(distances):
        for x, xs in enumerate(distances):
            mask[pad + y][pad + x] = sum(
                dx + dy <= radius**2 for dx in xs for dy in ys
            ) / 4
    kernel = gaussian_kernel(sigma * SCALE)
    horizontal = blur_rows(mask, kernel)
    vertical = blur_rows(zip(*horizontal), kernel)
    return size, (bytes(round(alpha * value) for value in row) for row in zip(*vertical))


def png_chunk(kind, payload):
    return struct.pack(">I", len(payload)) + kind + payload + struct.pack(
        ">I", zlib.crc32(kind + payload)
    )


def write_shadow(path, sigma, alpha):
    size, rows = shadow_alpha(sigma, alpha)
    data = bytearray()
    for row in rows:
        rgba = bytearray(size * 4)
        rgba[3::4] = row
        data.extend(b"\0" + rgba)
    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", header)
        + png_chunk(b"IDAT", zlib.compress(data, level=9))
        + png_chunk(b"IEND", b"")
    )


if __name__ == "__main__":
    images = Path(__file__).resolve().parent
    # Slint applies the 3 px and 8 px offsets when positioning the images.
    write_shadow(images / "card-shadow.png", sigma=4, alpha=0x70)
    write_shadow(images / "card-shadow-hover.png", sigma=11, alpha=0xA0)
